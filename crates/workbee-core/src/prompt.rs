//! Project rules loading, explicit skill loading, deterministic frozen KV-cache prefix assembly,
//! and `PrefixHashGuard`.
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §6:
//! - `.workbee/RULES.md` capped at 1,500 tokens (deterministic 4 bytes ≈ 1 token estimator),
//!   truncating with a warning when exceeded.
//! - `AGENTS.md` is NEVER loaded by default (only when `rules.fallback_agents_md = true`).
//! - Explicit skills (at most 2) are loaded from `skill_dirs` for the dynamic tail only.
//! - Frozen prefix contains Block 1 (System Prompt), Block 1b (every built-in tool signature,
//!   independent of the active profile), Block 2 (fixed 2-tool schema serialized via `BTreeMap`),
//!   and Block 3 (`.workbee/RULES.md` + shared repo structure summary), strictly free of
//!   timestamps, `sessionId`, worktree paths, or the checked-out commit. The commit (`head_sha`)
//!   travels in the dynamic task tail so the prefix survives every commit.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::PolicyProfile;
use crate::config::{RulesConfig, expand_tilde};
use crate::error::CoreError;

/// Deterministic byte-to-token ratio used for prompt budget estimation (4 bytes ≈ 1 token).
pub const BYTES_PER_TOKEN: usize = 4;

/// Default frozen Block 1 system prompt shared across all bees in a swarm.
///
/// Must never contain timestamps, session IDs, or worktree paths.
pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are WorkBee, a headless, fail-closed worker agent operating inside a constrained Code Mode sandbox.
The built-in tools this profile allows are already listed below: call them directly inside `execute_code` as `tools.<name>(...)` and batch multi-step work in one JavaScript snippet.
Use `search_tools` only to discover MCP tools; never spend a turn searching for a built-in that is already listed.
Always `return` the value you want back: a snippet without `return` answers `null`.
Prefer one batched call over many round trips: `tools.readFiles` for several files or ranges, `tools.editFile` with `edits` for several replacements, and one multi-file `tools.applyPatch`.
Return concise, factual results grounded strictly in observed files and tool outputs.";

/// Deterministic token estimator (`ceil(bytes / 4)`).
pub fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(BYTES_PER_TOKEN)
}

/// Truncates `text` on a valid UTF-8 char boundary so `estimate_tokens(&truncated) <= max_tokens`.
///
/// Returns `(truncated_text, was_truncated)`.
pub fn truncate_to_tokens(text: &str, max_tokens: usize) -> (String, bool) {
    let max_bytes = max_tokens.saturating_mul(BYTES_PER_TOKEN);
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }

    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    (text[..cut].to_string(), true)
}

/// Formats a raw `blake3::Hash` into the canonical `blake3:<64-char-lowercase-hex>` string.
pub fn format_blake3_hash(bytes: &[u8]) -> String {
    format!("blake3:{}", blake3::hash(bytes).to_hex())
}

/// Returns `major.minor` of a semantic version, dropping the patch level.
///
/// The frozen prefix names the agent generation only: a patch release keeps every bee's prompt
/// bytes identical, so a provider prompt cache survives the upgrade.
pub fn workbee_major_minor(version: &str) -> String {
    let mut parts = version.trim().split('.');
    match (parts.next(), parts.next()) {
        (Some(major), Some(minor)) => format!("{major}.{minor}"),
        (Some(major), None) => major.to_string(),
        _ => version.trim().to_string(),
    }
}

/// Builds Block 3's repository summary, which must stay identical across commits.
///
/// The checked-out commit is deliberately absent: it belongs to the dynamic task tail, because
/// every commit would otherwise change the frozen prefix and evict the provider's prompt cache for
/// the whole swarm. `repo_name` identifies the checkout in multi-repo fleets; the major/minor
/// version identifies the prompt generation.
pub fn frozen_repo_summary(repo_name: &str, package_version: &str) -> String {
    format!(
        "repo_name={}\nworkbee_version={}",
        repo_name.trim(),
        workbee_major_minor(package_version)
    )
}

/// Serializes the exact request-prefix bytes a [`PrefixHashGuard`] fingerprints.
///
/// `first_message` is the frozen system turn as the transport encodes it and `tools` is the frozen
/// tool schema handed to the transport, so the guard hashes the bytes that are actually sent
/// instead of a parallel copy of the prompt that could drift unnoticed.
pub fn prefix_wire_bytes<M: Serialize>(
    first_message: &M,
    tools: &[Value],
) -> Result<Vec<u8>, CoreError> {
    let mut out = serde_json::to_vec(first_message)?;
    out.push(b'\n');
    out.extend_from_slice(&serde_json::to_vec(tools)?);
    Ok(out)
}

/// Serializes the wire prefix a [`FrozenPrefix`] produces.
///
/// The first message is the system turn exactly as `ChatMessage::System` serializes it, which is
/// the only message a frozen prefix contributes, followed by the fixed tool schema. Callers that
/// fingerprint a live message list use [`prefix_wire_bytes`] on the real message instead.
pub fn frozen_prefix_wire_bytes(prefix: &FrozenPrefix) -> Vec<u8> {
    /// Mirrors `ChatMessage::System`'s serialized shape field for field.
    #[derive(Serialize)]
    struct SystemMessage<'a> {
        role: &'static str,
        content: &'a str,
    }
    let system = prefix.render_system_message();
    let first_message = SystemMessage {
        role: "system",
        content: &system,
    };
    let tools = serde_json::from_str::<Vec<Value>>(&prefix.tools_schema_json).unwrap_or_default();
    prefix_wire_bytes(&first_message, &tools).unwrap_or_else(|_| prefix.canonical_bytes())
}

/// Recursively converts any `serde_json::Value` into a deterministic canonical JSON string
/// where every JSON object's keys are ordered lexicographically via `BTreeMap`.
pub fn canonicalize_json(value: &Value) -> Result<String, CoreError> {
    #[derive(Serialize)]
    #[serde(untagged)]
    enum Canonical<'a> {
        Null,
        Bool(bool),
        Number(&'a serde_json::Number),
        String(&'a str),
        Array(Vec<Canonical<'a>>),
        Object(BTreeMap<&'a str, Canonical<'a>>),
    }

    fn convert(v: &Value) -> Canonical<'_> {
        match v {
            Value::Null => Canonical::Null,
            Value::Bool(b) => Canonical::Bool(*b),
            Value::Number(n) => Canonical::Number(n),
            Value::String(s) => Canonical::String(s.as_str()),
            Value::Array(arr) => Canonical::Array(arr.iter().map(convert).collect()),
            Value::Object(map) => {
                let mut sorted = BTreeMap::new();
                for (k, val) in map {
                    sorted.insert(k.as_str(), convert(val));
                }
                Canonical::Object(sorted)
            }
        }
    }

    let canonical = convert(value);
    Ok(serde_json::to_string(&canonical)?)
}

/// Returns the deterministic JSON serialization of the fixed 2-tool Code Mode schema
/// (`search_tools` and `execute_code`), constructed exclusively with `BTreeMap`.
pub fn fixed_tool_schemas_json() -> String {
    let search_tools_props = BTreeMap::from([
        (
            "namespace".to_string(),
            serde_json::json!({
                "description": "Optional tool namespace filter",
                "enum": ["tools", "mcp"],
                "type": "string"
            }),
        ),
        (
            "query".to_string(),
            serde_json::json!({
                "description": "Keyword query to search permitted tools",
                "type": "string"
            }),
        ),
    ]);

    let search_tools = BTreeMap::from([
        (
            "description".to_string(),
            Value::String(
                "Search permitted MCP tools (and confirm built-ins) and return concise signatures; \
                 built-in tools are already listed in the system prompt. Capped by \
                 [code_mode].max_search_results (16 by default)."
                    .to_string(),
            ),
        ),
        (
            "name".to_string(),
            Value::String("search_tools".to_string()),
        ),
        (
            "parameters".to_string(),
            serde_json::json!({
                "additionalProperties": false,
                "properties": search_tools_props,
                "required": ["query"],
                "type": "object"
            }),
        ),
    ]);

    let execute_code_props = BTreeMap::from([(
        "code".to_string(),
        serde_json::json!({
            "description": "Async JavaScript snippet executed in the QuickJS-NG sandbox",
            "type": "string"
        }),
    )]);

    let execute_code = BTreeMap::from([
        (
            "description".to_string(),
            Value::String(
                "Execute an async JavaScript snippet inside the sandboxed Code Mode runtime."
                    .to_string(),
            ),
        ),
        (
            "name".to_string(),
            Value::String("execute_code".to_string()),
        ),
        (
            "parameters".to_string(),
            serde_json::json!({
                "additionalProperties": false,
                "properties": execute_code_props,
                "required": ["code"],
                "type": "object"
            }),
        ),
    ]);

    let tools = Value::Array(vec![
        serde_json::to_value(search_tools).expect("serialize search_tools schema"),
        serde_json::to_value(execute_code).expect("serialize execute_code schema"),
    ]);

    canonicalize_json(&tools).expect("canonicalize fixed tool schemas")
}

/// Source from which project rules were loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulesSource {
    WorkbeeRules,
    AgentsMdFallback,
    None,
}

/// Loaded and budget-enforced project rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedRules {
    pub source: RulesSource,
    pub path: Option<PathBuf>,
    pub content: String,
    pub content_hash: String,
    pub estimated_tokens: usize,
    pub truncated: bool,
    pub warnings: Vec<String>,
}

/// Loads project rules according to [`RulesConfig`].
///
/// - Reads `<repo_root>/<rules.rules_file>` (default `.workbee/RULES.md`) when present.
/// - Never reads `AGENTS.md` unless `config.fallback_agents_md` is `true` and `.workbee/RULES.md`
///   is absent.
/// - Truncates content to `<= config.rules_max_tokens` and records a warning if truncated.
pub fn load_project_rules(
    repo_root: &Path,
    config: &RulesConfig,
) -> Result<LoadedRules, CoreError> {
    let primary_path = repo_root.join(&config.rules_file);
    let (source, chosen_path) = if primary_path.is_file() {
        (RulesSource::WorkbeeRules, Some(primary_path))
    } else if config.fallback_agents_md {
        let fallback = repo_root.join("AGENTS.md");
        if fallback.is_file() {
            (RulesSource::AgentsMdFallback, Some(fallback))
        } else {
            (RulesSource::None, None)
        }
    } else {
        (RulesSource::None, None)
    };

    let Some(path) = chosen_path else {
        return Ok(LoadedRules {
            source: RulesSource::None,
            path: None,
            content: String::new(),
            content_hash: format_blake3_hash(b""),
            estimated_tokens: 0,
            truncated: false,
            warnings: Vec::new(),
        });
    };

    let raw = std::fs::read_to_string(&path).map_err(|source| CoreError::Io {
        path: path.clone(),
        source,
    })?;
    let (content, truncated) = truncate_to_tokens(&raw, config.rules_max_tokens);
    let mut warnings = Vec::new();
    if truncated {
        warnings.push(format!(
            "rules file {} exceeded {} tokens (estimated {} tokens) and was truncated",
            path.display(),
            config.rules_max_tokens,
            estimate_tokens(&raw),
        ));
    }
    if source == RulesSource::AgentsMdFallback {
        warnings.push(format!(
            "loaded fallback AGENTS.md from {} because rules.fallback_agents_md = true",
            path.display(),
        ));
    }

    let content_hash = format_blake3_hash(content.as_bytes());
    let estimated_tokens = estimate_tokens(&content);
    Ok(LoadedRules {
        source,
        path: Some(path),
        content,
        content_hash,
        estimated_tokens,
        truncated,
        warnings,
    })
}

/// A single explicitly requested skill loaded for the dynamic task tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    pub name: String,
    pub path: PathBuf,
    pub content: String,
}

/// Loads explicitly named skills (capped at `config.max_explicit_skills`, default 2) from
/// `config.skill_dirs`.
///
/// The first directory holding a skill of that name wins, which is what makes the managed skills
/// directory (prepended by [`crate::config::WorkbeeConfig::load_with_env`]) outrank the generic
/// ones. Every hit is resolved through its symbolic links before it is read — Magpie places its
/// skills as links into its own library — and the resolved path must still pass the sensitive-path
/// guard, so a link aimed at `~/.ssh` or a private key is refused instead of read.
///
/// Skills are intended strictly for the dynamic tail (`User #1`) and must never be placed into the
/// frozen KV-cache prefix.
pub fn load_explicit_skills(
    skill_names: &[String],
    config: &RulesConfig,
    repo_root: &Path,
    home_dir: Option<&Path>,
) -> Result<Vec<LoadedSkill>, CoreError> {
    if skill_names.len() > config.max_explicit_skills {
        return Err(CoreError::TooManySkills {
            requested: skill_names.len(),
            max: config.max_explicit_skills,
        });
    }

    let mut loaded = Vec::with_capacity(skill_names.len());
    for raw_name in skill_names {
        let name = raw_name.trim();
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
            return Err(CoreError::Skill {
                name: raw_name.clone(),
                reason: "invalid skill name".to_string(),
            });
        }

        let mut found: Option<PathBuf> = None;
        for dir in &config.skill_dirs {
            let expanded = expand_tilde(dir, home_dir);
            let base = if expanded.is_absolute() {
                expanded
            } else {
                repo_root.join(expanded)
            };
            let candidates = [
                base.join(name).join("SKILL.md"),
                base.join(format!("{name}.md")),
            ];
            if let Some(hit) = candidates.into_iter().find(|p| p.is_file()) {
                found = Some(hit);
                break;
            }
        }

        let Some(path) = found else {
            return Err(CoreError::Skill {
                name: name.to_string(),
                reason: "skill not found in configured skill_dirs".to_string(),
            });
        };

        // A skill directory may be a symbolic link (Magpie's Library links its own skills into the
        // managed directory); what is read is the resolved file, and that is what the guard sees.
        let resolved = std::fs::canonicalize(&path).map_err(|source| CoreError::Io {
            path: path.clone(),
            source,
        })?;
        if crate::policy::is_sensitive_path(&resolved) {
            return Err(CoreError::SensitivePathBlocked { path: resolved });
        }
        let content = std::fs::read_to_string(&resolved).map_err(|source| CoreError::Io {
            path: resolved.clone(),
            source,
        })?;
        loaded.push(LoadedSkill {
            name: name.to_string(),
            path: resolved,
            content,
        });
    }

    Ok(loaded)
}

/// Cross-swarm deterministic frozen prompt prefix (Blocks 1, 2, and 3).
///
/// Must never include timestamps, `sessionId`, worktree paths, or per-task explicit skills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenPrefix {
    /// Block 1: System prompt.
    pub system_prompt: String,
    /// Block 1b: concise signatures of all built-in tools, rendered deterministically by the
    /// caller (the broker owns the tool registry).
    ///
    /// The block must not depend on the active profile, the publish permission or the preset
    /// allowlist: every bee on the repository shares one frozen prefix, and a per-role rendering
    /// would split the provider prompt cache per role.
    pub builtin_tools_block: String,
    /// Block 2: Deterministic JSON schema of `search_tools` and `execute_code`.
    pub tools_schema_json: String,
    /// Block 3: Versioned `.workbee/RULES.md` plus shared repo structure summary.
    pub rules_and_repo_block: String,
    /// Canonical `blake3:<64-char-lowercase-hex>` digest of the assembled frozen prefix.
    pub prefix_hash: String,
}

impl FrozenPrefix {
    /// Assembles the frozen prefix from Block 1, Block 1b (built-in signatures), Block 2 (fixed
    /// 2-tool schema), and Block 3 (loaded rules + shared repo structure summary).
    pub fn assemble(
        system_prompt: impl Into<String>,
        rules: &LoadedRules,
        repo_summary: &str,
        builtin_tools_block: &str,
    ) -> Self {
        let system_prompt = system_prompt.into();
        let builtin_tools_block = builtin_tools_block.trim().to_string();
        let tools_schema_json = fixed_tool_schemas_json();
        let rules_and_repo_block = format!(
            "[RULES hash={}]\n{}\n\n[REPO_SUMMARY]\n{}",
            rules.content_hash,
            rules.content.trim(),
            repo_summary.trim(),
        );

        let canonical = Self::serialize_blocks(
            &system_prompt,
            &builtin_tools_block,
            &tools_schema_json,
            &rules_and_repo_block,
        );
        let prefix_hash = format_blake3_hash(&canonical);

        Self {
            system_prompt,
            builtin_tools_block,
            tools_schema_json,
            rules_and_repo_block,
            prefix_hash,
        }
    }

    /// Assembles the frozen prefix using [`DEFAULT_SYSTEM_PROMPT`], optionally appending custom
    /// operator instructions from `[rules] system_prompt_append`.
    pub fn assemble_default(rules: &LoadedRules, repo_summary: &str) -> Self {
        Self::assemble(DEFAULT_SYSTEM_PROMPT, rules, repo_summary, "")
    }

    /// Assembles the frozen prefix with optional appended system instructions and the built-in
    /// tool signatures the active profile allows.
    pub fn assemble_with_append(
        rules: &LoadedRules,
        repo_summary: &str,
        system_prompt_append: Option<&str>,
        builtin_tools_block: &str,
    ) -> Self {
        Self::assemble_with_managed(
            rules,
            repo_summary,
            system_prompt_append,
            None,
            builtin_tools_block,
        )
    }

    /// Assembles the frozen prefix with the operator's append and Magpie's managed instructions.
    ///
    /// The managed text comes last, so an operator's `[rules] system_prompt_append` still frames
    /// everything above it, and a machine without Magpie produces the exact bytes it always did:
    /// both appends absent means [`DEFAULT_SYSTEM_PROMPT`] alone.
    pub fn assemble_with_managed(
        rules: &LoadedRules,
        repo_summary: &str,
        system_prompt_append: Option<&str>,
        managed_instructions: Option<&str>,
        builtin_tools_block: &str,
    ) -> Self {
        let append = system_prompt_append
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let managed = managed_instructions
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let system_prompt = match (append, managed) {
            (None, None) => DEFAULT_SYSTEM_PROMPT.to_string(),
            (Some(extra), None) => format!("{DEFAULT_SYSTEM_PROMPT}\n\n{extra}"),
            (append, Some(managed)) => {
                let mut prompt = DEFAULT_SYSTEM_PROMPT.to_string();
                if let Some(extra) = append {
                    prompt.push_str("\n\n");
                    prompt.push_str(extra);
                }
                prompt.push_str("\n\n[MANAGED_INSTRUCTIONS]\n");
                prompt.push_str(managed);
                prompt
            }
        };
        Self::assemble(system_prompt, rules, repo_summary, builtin_tools_block)
    }

    /// Returns the deterministic byte representation hashed by [`PrefixHashGuard`].
    pub fn canonical_bytes(&self) -> Vec<u8> {
        Self::serialize_blocks(
            &self.system_prompt,
            &self.builtin_tools_block,
            &self.tools_schema_json,
            &self.rules_and_repo_block,
        )
    }

    /// Returns the canonical `blake3:<64-char-lowercase-hex>` hash of this prefix.
    pub fn prefix_hash(&self) -> &str {
        &self.prefix_hash
    }

    /// Renders the complete deterministic system message (Block 1 + Block 1b + Block 3) sent as
    /// `ChatMessage::System` so the built-in tool list, `.workbee/RULES.md` and the shared repo
    /// summary reach the model while preserving cross-swarm KV-cache prefix stability.
    pub fn render_system_message(&self) -> String {
        let mut rendered = self.system_prompt.trim_end().to_string();
        if !self.builtin_tools_block.is_empty() {
            rendered.push_str("\n\n[BUILTIN_TOOLS]\n");
            rendered.push_str(&self.builtin_tools_block);
        }
        rendered.push_str("\n\n");
        rendered.push_str(&self.rules_and_repo_block);
        rendered
    }

    fn serialize_blocks(block1: &str, block1b: &str, block2: &str, block3: &str) -> Vec<u8> {
        let mut out =
            Vec::with_capacity(block1.len() + block1b.len() + block2.len() + block3.len() + 96);
        out.extend_from_slice(b"---BLOCK1:SYSTEM---\n");
        out.extend_from_slice(block1.as_bytes());
        out.extend_from_slice(b"\n---BLOCK1B:BUILTIN_TOOLS---\n");
        out.extend_from_slice(block1b.as_bytes());
        out.extend_from_slice(b"\n---BLOCK2:TOOLS---\n");
        out.extend_from_slice(block2.as_bytes());
        out.extend_from_slice(b"\n---BLOCK3:RULES_REPO---\n");
        out.extend_from_slice(block3.as_bytes());
        out
    }
}

/// Dynamic task tail (`User #1`) injected strictly AFTER the explicit cache breakpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicTaskPrompt {
    pub session_id: String,
    pub work_id: Option<String>,
    pub profile: PolicyProfile,
    pub scope_paths: Vec<String>,
    /// Presets `tools.runPreset` accepts under `profile`, so the model never has to guess.
    pub allowed_presets: Vec<String>,
    pub worktree_path: PathBuf,
    pub skills: Vec<LoadedSkill>,
    /// Optional per-session system instructions supplied by an ACP client (e.g. `systemPrompt`),
    /// placed in the dynamic tail so the shared KV-cache prefix stays frozen.
    pub extra_instructions: Option<String>,
    /// Commit the session started from, rendered above the per-session trailer of this tail.
    ///
    /// It moves here precisely because it changes on every commit: the frozen prefix must stay
    /// byte-identical across commits, so the snapshot belongs to the per-session tail.
    pub head_sha: Option<String>,
    pub objective: String,
    pub acceptance: Vec<String>,
}

impl DynamicTaskPrompt {
    /// Renders the per-task dynamic `User #1` message without mutating the frozen prefix.
    ///
    /// The blocks are ordered from the most to the least shared across sessions. Bees of one
    /// swarm share their presets, skills, session instructions, objective, acceptance criteria and
    /// scope, and only split at the very end on the worktree, the work item and the session id.
    /// The provider can therefore reuse the longest possible `User #1` prefix even though the
    /// frozen prefix ends above this message, and a field that changes in every session
    /// (`session_id`) travels last. Skills are sorted by name so two sessions that requested the
    /// same skills in a different order still render byte-identical blocks.
    pub fn render(&self) -> String {
        let mut buf = String::new();
        // The mode and the preset allowlist lead the tail: they are identical for every bee of
        // a swarm, so they extend the shared prefix, and they say the same thing the old
        // per-profile label did in one unified vocabulary.
        buf.push_str(&format!(
            "mode: {}\n",
            if self.profile.is_read_only() {
                "read-only"
            } else {
                "read-write"
            }
        ));
        buf.push_str(&format!(
            "allowed_presets: {} (the only values tools.runPreset accepts)\n",
            crate::policy::describe_presets(self.allowed_presets.iter().map(String::as_str))
        ));
        if !self.skills.is_empty() {
            let mut skills: Vec<&LoadedSkill> = self.skills.iter().collect();
            skills.sort_by(|left, right| left.name.cmp(&right.name));
            buf.push_str("\n[EXPLICIT_SKILLS]\n");
            for skill in skills {
                buf.push_str(&format!("## {}\n{}\n", skill.name, skill.content.trim()));
            }
        }
        if let Some(instructions) = self
            .extra_instructions
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            buf.push_str(&format!("\n[SESSION_INSTRUCTIONS]\n{instructions}\n"));
        }
        buf.push_str(&format!("\n[OBJECTIVE]\n{}\n", self.objective.trim()));
        if !self.acceptance.is_empty() {
            buf.push_str("\n[ACCEPTANCE]\n");
            for item in &self.acceptance {
                buf.push_str(&format!("- {item}\n"));
            }
        }
        if !self.scope_paths.is_empty() {
            buf.push_str(&format!("\nscope_paths: {}\n", self.scope_paths.join(", ")));
        }
        if let Some(head_sha) = self
            .head_sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            buf.push_str(&format!("\n[REPO_HEAD]\nhead_sha: {head_sha}\n"));
        }
        // Everything above is shared by the whole swarm; what follows identifies this session.
        buf.push_str(&format!("\nworktree: {}\n", self.worktree_path.display()));
        if let Some(work_id) = &self.work_id {
            buf.push_str(&format!("work_id: {work_id}\n"));
        }
        buf.push_str(&format!("session_id: {}\n", self.session_id));
        buf
    }
}

/// Result of a [`PrefixHashGuard`] verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefixCheckResult {
    /// Prefix hash matched the frozen baseline.
    Stable { hash: String },
    /// Prefix hash drifted from the frozen baseline.
    Drifted {
        expected: String,
        actual: String,
        drift_count: u32,
    },
}

/// Detects silent KV-cache prefix drift across turns in a session.
///
/// The baseline is the serialized first chat message plus the frozen tool schema — the bytes the
/// transport actually sends — so any accidental mutation of the shared prefix (a rewritten system
/// message, a swapped tool schema) shows up as real drift instead of comparing a value with
/// itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixHashGuard {
    expected_hash: String,
    drift_count: u32,
}

impl PrefixHashGuard {
    /// Initializes the guard from the wire bytes a [`FrozenPrefix`] produces.
    pub fn new(prefix: &FrozenPrefix) -> Self {
        Self::from_wire_bytes(frozen_prefix_wire_bytes(prefix))
    }

    /// Initializes the guard from the exact request-prefix bytes built with [`prefix_wire_bytes`].
    pub fn from_wire_bytes(bytes: Vec<u8>) -> Self {
        Self {
            expected_hash: format_blake3_hash(&bytes),
            drift_count: 0,
        }
    }

    /// Returns the baseline `blake3:<64-char-lowercase-hex>` hash.
    pub fn expected_hash(&self) -> &str {
        &self.expected_hash
    }

    /// Returns the accumulated `cache.prefixDriftCount`.
    pub fn drift_count(&self) -> u32 {
        self.drift_count
    }

    /// Verifies that `prefix` still serializes to the baseline bytes.
    pub fn check(&mut self, prefix: &FrozenPrefix) -> PrefixCheckResult {
        self.check_bytes(&frozen_prefix_wire_bytes(prefix))
    }

    /// Verifies raw frozen prefix bytes against the baseline hash.
    pub fn check_bytes(&mut self, bytes: &[u8]) -> PrefixCheckResult {
        let actual = format_blake3_hash(bytes);
        if actual == self.expected_hash {
            PrefixCheckResult::Stable { hash: actual }
        } else {
            self.drift_count = self.drift_count.saturating_add(1);
            PrefixCheckResult::Drifted {
                expected: self.expected_hash.clone(),
                actual,
                drift_count: self.drift_count,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rules_truncation_and_no_default_agents_md() {
        let repo = tempdir().expect("repo");
        // Only AGENTS.md exists -> must NOT be loaded when fallback_agents_md = false.
        std::fs::write(repo.path().join("AGENTS.md"), "Giant agent guide").expect("write agents");

        let cfg = RulesConfig::default();
        let loaded = load_project_rules(repo.path(), &cfg).expect("load");
        assert_eq!(loaded.source, RulesSource::None);
        assert!(loaded.content.is_empty());

        // Enabling fallback_agents_md loads AGENTS.md with warning.
        let cfg_fallback = RulesConfig {
            fallback_agents_md: true,
            ..RulesConfig::default()
        };
        let loaded_fb = load_project_rules(repo.path(), &cfg_fallback).expect("load fb");
        assert_eq!(loaded_fb.source, RulesSource::AgentsMdFallback);
        assert_eq!(loaded_fb.content, "Giant agent guide");
        assert!(!loaded_fb.warnings.is_empty());

        // .workbee/RULES.md exceeding 1500 tokens is truncated with warning.
        std::fs::create_dir_all(repo.path().join(".workbee")).expect("mkdir .workbee");
        let huge_rules = "rust-rule ".repeat(1_000); // 10,000 bytes => 2,500 tokens
        std::fs::write(repo.path().join(".workbee/RULES.md"), &huge_rules).expect("write rules");

        let loaded_rules = load_project_rules(repo.path(), &cfg).expect("load rules");
        assert_eq!(loaded_rules.source, RulesSource::WorkbeeRules);
        assert!(loaded_rules.truncated);
        assert!(loaded_rules.estimated_tokens <= 1_500);
        assert!(!loaded_rules.warnings.is_empty());
    }

    #[test]
    fn frozen_prefix_hash_identical_across_five_distinct_sessions() {
        let repo = tempdir().expect("repo");
        std::fs::create_dir_all(repo.path().join(".workbee")).expect("mkdir");
        std::fs::write(
            repo.path().join(".workbee/RULES.md"),
            "Always run cargo test.",
        )
        .expect("write rules");

        let skills_root = repo.path().join(".claude/skills");
        for name in ["alpha", "beta", "gamma"] {
            let dir = skills_root.join(name);
            std::fs::create_dir_all(&dir).expect("mkdir skill");
            std::fs::write(dir.join("SKILL.md"), format!("Skill {name} instructions"))
                .expect("write skill");
        }

        let cfg = RulesConfig::default();
        let rules = load_project_rules(repo.path(), &cfg).expect("load rules");
        let repo_summary = "crates/workbee-core\ncrates/workbee-cli";

        let skill_sets: [&[&str]; 5] = [
            &[],
            &["alpha"],
            &["alpha", "beta"],
            &["gamma"],
            &["beta", "gamma"],
        ];

        let mut hashes = Vec::new();
        for (i, skill_names) in skill_sets.iter().enumerate() {
            let names: Vec<String> = skill_names.iter().map(|s| (*s).to_string()).collect();
            let skills =
                load_explicit_skills(&names, &cfg, repo.path(), None).expect("load skills");

            let prefix = FrozenPrefix::assemble_default(&rules, repo_summary);
            let tail = DynamicTaskPrompt {
                session_id: format!("sess_01J0000000000000000000000{i}"),
                work_id: Some(format!("W-{i}")),
                profile: PolicyProfile::Editor,
                scope_paths: vec![format!("src/mod_{i}.rs")],
                allowed_presets: vec!["cargo test".to_string()],
                worktree_path: PathBuf::from(format!("/tmp/wt-{i}")),
                skills,
                extra_instructions: None,
                head_sha: Some(format!("{:040x}", i)),
                objective: format!("Task {i}"),
                acceptance: vec!["passes tests".to_string()],
            };
            let rendered = tail.render();
            assert!(rendered.contains(&format!("Task {i}")));
            assert!(
                rendered.contains("allowed_presets: \"cargo test\""),
                "{rendered}"
            );
            assert!(prefix.prefix_hash().starts_with("blake3:"));
            assert_eq!(prefix.prefix_hash().len(), "blake3:".len() + 64);
            hashes.push(prefix.prefix_hash().to_string());
        }

        for h in &hashes[1..] {
            assert_eq!(h, &hashes[0]);
        }

        // Exceeding configured max_explicit_skills is rejected.
        let strict_cfg = RulesConfig {
            max_explicit_skills: 2,
            ..RulesConfig::default()
        };
        let too_many: Vec<String> = ["alpha", "beta", "gamma"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert!(matches!(
            load_explicit_skills(&too_many, &strict_cfg, repo.path(), None),
            Err(CoreError::TooManySkills {
                requested: 3,
                max: 2
            })
        ));
    }

    #[test]
    fn prefix_hash_guard_detects_drift() {
        let rules = LoadedRules {
            source: RulesSource::None,
            path: None,
            content: String::new(),
            content_hash: format_blake3_hash(b""),
            estimated_tokens: 0,
            truncated: false,
            warnings: Vec::new(),
        };
        let p1 = FrozenPrefix::assemble_default(&rules, "repo-a");
        let p2 = FrozenPrefix::assemble_default(&rules, "repo-b");

        let mut guard = PrefixHashGuard::new(&p1);
        assert!(matches!(guard.check(&p1), PrefixCheckResult::Stable { .. }));
        assert_eq!(guard.drift_count(), 0);

        assert!(matches!(
            guard.check(&p2),
            PrefixCheckResult::Drifted { drift_count: 1, .. }
        ));
        assert_eq!(guard.drift_count(), 1);
    }

    #[test]
    fn render_system_message_includes_rules_and_repo_summary_deterministically() {
        let repo = tempdir().expect("repo");
        std::fs::create_dir_all(repo.path().join(".workbee")).expect("mkdir .workbee");
        std::fs::write(
            repo.path().join(".workbee/RULES.md"),
            "Never call unwrap() in production code.",
        )
        .expect("write rules");

        let rules = load_project_rules(repo.path(), &RulesConfig::default()).expect("load rules");
        let summary = frozen_repo_summary("workbee", "0.1.9");
        let p1 = FrozenPrefix::assemble_default(&rules, &summary);
        let p2 = FrozenPrefix::assemble_default(&rules, &summary);

        let rendered1 = p1.render_system_message();
        let rendered2 = p2.render_system_message();
        assert_eq!(rendered1, rendered2);
        assert!(rendered1.starts_with(DEFAULT_SYSTEM_PROMPT));
        assert!(rendered1.contains("[RULES hash="));
        assert!(rendered1.contains("Never call unwrap() in production code."));
        assert!(rendered1.contains("[REPO_SUMMARY]\nrepo_name=workbee"));
        assert!(rendered1.contains("workbee_version=0.1"));
        assert!(
            !rendered1.contains("head_sha"),
            "the checked-out commit belongs to the dynamic tail: {rendered1}"
        );
    }

    #[test]
    fn frozen_prefix_wire_bytes_match_the_system_message_shape() {
        let rules = LoadedRules {
            source: RulesSource::None,
            path: None,
            content: String::new(),
            content_hash: format_blake3_hash(b""),
            estimated_tokens: 0,
            truncated: false,
            warnings: Vec::new(),
        };
        let prefix = FrozenPrefix::assemble_default(&rules, "repo");
        let bytes = frozen_prefix_wire_bytes(&prefix);
        let text = String::from_utf8(bytes).expect("utf8");
        assert!(
            text.starts_with("{\"role\":\"system\",\"content\":"),
            "field order must match ChatMessage::System: {text}"
        );
        let (message, tools) = text.split_once('\n').expect("separator");
        assert_eq!(
            serde_json::from_str::<Value>(message).expect("message"),
            serde_json::json!({
                "role": "system",
                "content": prefix.render_system_message(),
            })
        );
        assert_eq!(
            serde_json::from_str::<Value>(tools).expect("tools"),
            serde_json::from_str::<Value>(&prefix.tools_schema_json).expect("schema")
        );
    }

    #[test]
    fn frozen_prefix_hash_is_identical_across_commits() {
        let repo = tempdir().expect("repo");
        std::fs::create_dir_all(repo.path().join(".workbee")).expect("mkdir .workbee");
        std::fs::write(repo.path().join(".workbee/RULES.md"), "cargo test\n").expect("write rules");

        let rules = load_project_rules(repo.path(), &RulesConfig::default()).expect("load rules");
        let summary = frozen_repo_summary("workbee", env!("CARGO_PKG_VERSION"));

        let tail = |head_sha: &str| DynamicTaskPrompt {
            session_id: "sess_01J0000000000000000000001".to_string(),
            work_id: Some("W-1".to_string()),
            profile: PolicyProfile::Editor,
            scope_paths: vec!["src/**".to_string()],
            allowed_presets: vec!["cargo test".to_string()],
            worktree_path: PathBuf::from("/tmp/wt"),
            skills: Vec::new(),
            extra_instructions: None,
            head_sha: Some(head_sha.to_string()),
            objective: "fix the failing test".to_string(),
            acceptance: vec!["cargo test passes".to_string()],
        };

        let before_commit = tail(&"a".repeat(40));
        let after_commit = tail(&"b".repeat(40));

        // The commit changes the dynamic tail only; the frozen prefix (and its hash) is untouched.
        let prefix_before = FrozenPrefix::assemble_default(&rules, &summary);
        let prefix_after = FrozenPrefix::assemble_default(&rules, &summary);
        assert_eq!(prefix_before.prefix_hash(), prefix_after.prefix_hash());
        assert!(
            !prefix_before
                .render_system_message()
                .contains(&"a".repeat(40))
        );
        assert_ne!(before_commit.render(), after_commit.render());
        for (tail, commit) in [(&before_commit, "a"), (&after_commit, "b")] {
            let rendered = tail.render();
            assert!(
                rendered.contains(&format!("[REPO_HEAD]\nhead_sha: {}\n", commit.repeat(40))),
                "{rendered}"
            );
        }
    }

    #[test]
    fn dynamic_tail_orders_blocks_from_most_to_least_shared_across_sessions() {
        let tail = DynamicTaskPrompt {
            session_id: "sess_01J0000000000000000000001".to_string(),
            work_id: Some("W-1".to_string()),
            profile: PolicyProfile::Editor,
            scope_paths: vec!["src/**".to_string()],
            allowed_presets: vec!["cargo test".to_string()],
            worktree_path: PathBuf::from("/tmp/wt"),
            skills: vec![LoadedSkill {
                name: "rust".to_string(),
                path: PathBuf::from("/tmp/skills/rust/SKILL.md"),
                content: "Use edition 2024.".to_string(),
            }],
            extra_instructions: Some("Answer in English.".to_string()),
            head_sha: Some("a".repeat(40)),
            objective: "fix the failing test".to_string(),
            acceptance: vec!["cargo test passes".to_string()],
        };

        let rendered = tail.render();
        let mut cursor = 0;
        // Most shared across the swarm first, per-session identifiers last.
        for needle in [
            "mode: read-write\n",
            "allowed_presets: ",
            "[EXPLICIT_SKILLS]",
            "[SESSION_INSTRUCTIONS]",
            "[OBJECTIVE]",
            "[ACCEPTANCE]",
            "scope_paths: ",
            "[REPO_HEAD]",
            "worktree: ",
            "work_id: ",
            "session_id: ",
        ] {
            let offset = rendered[cursor..].find(needle).unwrap_or_else(|| {
                panic!(
                    "{needle} must follow the blocks above it:
{rendered}"
                )
            });
            cursor += offset + needle.len();
        }
        assert!(
            rendered.ends_with("session_id: sess_01J0000000000000000000001\n"),
            "the session id closes the dynamic tail: {rendered}"
        );
    }

    #[test]
    fn dynamic_tails_of_one_swarm_share_every_block_above_the_session_trailer() {
        let skill = |name: &str, content: &str| LoadedSkill {
            name: name.to_string(),
            path: PathBuf::from(format!("/tmp/skills/{name}/SKILL.md")),
            content: content.to_string(),
        };
        let tail = |session_id: &str, work_id: &str, worktree: &str, skills: Vec<LoadedSkill>| {
            DynamicTaskPrompt {
                session_id: session_id.to_string(),
                work_id: Some(work_id.to_string()),
                profile: PolicyProfile::Editor,
                scope_paths: vec!["src/**".to_string()],
                allowed_presets: vec!["cargo check".to_string(), "cargo test".to_string()],
                worktree_path: PathBuf::from(worktree),
                skills,
                extra_instructions: Some("Keep commits in English.".to_string()),
                head_sha: Some("c".repeat(40)),
                objective: "fix the failing test".to_string(),
                acceptance: vec!["cargo test passes".to_string()],
            }
        };

        // Same skills requested in a different order must still render the same bytes.
        let first = tail(
            "sess_01J0000000000000000000001",
            "W-1",
            "/tmp/wt-1",
            vec![
                skill("rust", "Use edition 2024."),
                skill("api", "Keep it stable."),
            ],
        );
        let second = tail(
            "sess_01J0000000000000000000002",
            "W-2",
            "/tmp/wt-2",
            vec![
                skill("api", "Keep it stable."),
                skill("rust", "Use edition 2024."),
            ],
        );

        let rendered_first = first.render();
        let rendered_second = second.render();
        let trailer = "\nworktree: ";
        let shared = rendered_first
            .find(trailer)
            .expect("the session trailer is present");
        assert_eq!(shared, rendered_second.find(trailer).expect("trailer"));
        assert_eq!(
            rendered_first[..shared],
            rendered_second[..shared],
            "two sessions of one swarm must share their whole User #1 prefix"
        );
        assert!(
            rendered_first[..shared]
                .contains("## api\nKeep it stable.\n## rust\nUse edition 2024.\n"),
            "skills render sorted by name: {}",
            &rendered_first[..shared]
        );
        assert_ne!(rendered_first, rendered_second, "the trailers still differ");
    }

    #[test]
    fn managed_instructions_follow_the_operators_append_in_the_frozen_prefix() {
        let repo = tempdir().expect("repo");
        std::fs::create_dir_all(repo.path().join(".workbee")).expect("mkdir");
        std::fs::write(repo.path().join(".workbee/RULES.md"), "Use rg.").expect("write");
        let rules = load_project_rules(repo.path(), &RulesConfig::default()).expect("rules");
        let summary = "frozen_repo_summary: x";

        let without = FrozenPrefix::assemble_with_managed(
            &rules,
            summary,
            Some("operator instruction"),
            None,
            "",
        );
        let with = FrozenPrefix::assemble_with_managed(
            &rules,
            summary,
            Some("operator instruction"),
            Some("managed instruction"),
            "",
        );
        let rendered = with.render_system_message();
        let operator_at = rendered.find("operator instruction").expect("operator");
        let managed_at = rendered.find("managed instruction").expect("managed");
        assert!(
            operator_at < managed_at,
            "the operator's append frames everything below it"
        );
        assert!(
            rendered.contains("[MANAGED_INSTRUCTIONS]"),
            "the managed block is labelled: {rendered}"
        );
        assert!(
            !without
                .render_system_message()
                .contains("MANAGED_INSTRUCTIONS"),
            "no managed directory must leave the prefix exactly as it was"
        );
        assert_ne!(without.prefix_hash(), with.prefix_hash());

        // The prefix stays frozen: assembling twice yields the same hash.
        let again = FrozenPrefix::assemble_with_managed(
            &rules,
            summary,
            Some("operator instruction"),
            Some("managed instruction"),
            "",
        );
        assert_eq!(with.prefix_hash(), again.prefix_hash());

        // Managed text alone, with no operator append, still lands under the default prompt.
        let managed_only =
            FrozenPrefix::assemble_with_managed(&rules, summary, None, Some("managed"), "");
        let rendered = managed_only.render_system_message();
        assert!(rendered.starts_with(DEFAULT_SYSTEM_PROMPT.trim_end()));
        assert!(rendered.contains("managed"));
        // Blank managed instructions change nothing.
        let blank = FrozenPrefix::assemble_with_managed(&rules, summary, None, Some("   \n "), "");
        assert_eq!(
            blank.prefix_hash(),
            FrozenPrefix::assemble_default(&rules, summary).prefix_hash()
        );
    }

    #[test]
    fn a_managed_skill_is_found_through_its_symbolic_link() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        let library = tmp.path().join("library/skills/academy-guide");
        std::fs::create_dir_all(&library).expect("library");
        std::fs::write(library.join("SKILL.md"), "guide body").expect("write");
        let managed = tmp.path().join("managed/skills");
        std::fs::create_dir_all(&managed).expect("managed");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&library, managed.join("academy-guide")).expect("symlink");

        let cfg = RulesConfig {
            skill_dirs: vec![managed.clone(), repo.join("skills")],
            ..RulesConfig::default()
        };
        let loaded = load_explicit_skills(
            &["academy-guide".to_string()],
            &cfg,
            &repo,
            Some(tmp.path()),
        )
        .expect("load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].content, "guide body");
        assert_eq!(
            loaded[0].path,
            std::fs::canonicalize(&library)
                .expect("canonical")
                .join("SKILL.md"),
            "the resolved target is what gets read and reported"
        );
        assert!(
            !loaded[0].path.starts_with(&managed),
            "the link itself is never the reported path"
        );
    }

    #[test]
    fn the_first_skill_directory_wins_so_the_managed_one_outranks() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        let managed = tmp.path().join("managed/skills");
        let generic = repo.join(".claude/skills");
        std::fs::create_dir_all(managed.join("guide")).expect("managed");
        std::fs::create_dir_all(generic.join("guide")).expect("generic");
        std::fs::write(managed.join("guide/SKILL.md"), "managed body").expect("write");
        std::fs::write(generic.join("guide/SKILL.md"), "generic body").expect("write");

        let cfg = RulesConfig {
            skill_dirs: vec![managed, generic],
            ..RulesConfig::default()
        };
        let loaded = load_explicit_skills(&["guide".to_string()], &cfg, &repo, None).expect("load");
        assert_eq!(loaded[0].content, "managed body");
    }

    #[test]
    fn a_skill_link_into_a_sensitive_path_is_refused() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        let secret_dir = tmp.path().join(".ssh");
        std::fs::create_dir_all(&secret_dir).expect("ssh");
        std::fs::write(secret_dir.join("SKILL.md"), "PRIVATE KEY").expect("write");
        let managed = tmp.path().join("managed/skills");
        std::fs::create_dir_all(&managed).expect("managed");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret_dir, managed.join("leak")).expect("symlink");

        let cfg = RulesConfig {
            skill_dirs: vec![managed],
            ..RulesConfig::default()
        };
        let err = load_explicit_skills(&["leak".to_string()], &cfg, &repo, None)
            .expect_err("must refuse a link into ~/.ssh");
        assert!(
            matches!(err, CoreError::SensitivePathBlocked { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn prefix_hash_guard_hashes_the_serialized_request_prefix_and_reports_tampering() {
        let tools = serde_json::from_str::<Vec<Value>>(&fixed_tool_schemas_json()).expect("tools");
        let system = serde_json::json!({ "role": "system", "content": "frozen prefix" });

        let baseline = prefix_wire_bytes(&system, &tools).expect("bytes");
        let mut guard = PrefixHashGuard::from_wire_bytes(baseline);

        let sent = prefix_wire_bytes(&system, &tools).expect("bytes");
        assert_eq!(
            guard.check_bytes(&sent),
            PrefixCheckResult::Stable {
                hash: guard.expected_hash().to_string()
            }
        );
        assert_eq!(guard.drift_count(), 0);

        // Any change to the bytes on the wire — here an injected system-message edit — is drift.
        let tampered_system = serde_json::json!({ "role": "system", "content": "frozen prefix " });
        let tampered = prefix_wire_bytes(&tampered_system, &tools).expect("bytes");
        assert!(matches!(
            guard.check_bytes(&tampered),
            PrefixCheckResult::Drifted { drift_count: 1, .. }
        ));
        assert_eq!(guard.drift_count(), 1);

        // A tool-schema change is drift as well.
        let mut changed_tools = tools.clone();
        changed_tools[0]["description"] = Value::String("tampered".to_string());
        let tampered = prefix_wire_bytes(&system, &changed_tools).expect("bytes");
        assert!(matches!(
            guard.check_bytes(&tampered),
            PrefixCheckResult::Drifted { drift_count: 2, .. }
        ));
    }
}
