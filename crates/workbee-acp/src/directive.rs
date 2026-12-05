//! Optional, non-escalating `<!-- workbee: {...} -->` prompt directive.
//!
//! Generic ACP orchestrators cannot send `_meta.workbee`, so a prompt may start with one HTML
//! comment that carries per-task tracking data. The directive is a *narrowing-only* channel:
//!
//! - it may set tracking tags (`tags`, `workId`, `projectId`), request explicit `skills`, and
//!   narrow `scopePaths` to a subset of what the session already allows;
//! - it can never change the profile or raise a ceiling: every other field is ignored and
//!   reported, never applied.
//!
//! Parsing is total: a malformed directive is reported as a warning and the prompt is forwarded
//! unchanged, so a typo never aborts the turn and never silently grants anything.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

use serde_json::{Map, Value};

/// Opening token of a directive comment.
const OPEN: &str = "<!--";
/// Closing token of a directive comment.
const CLOSE: &str = "-->";
/// Keyword that marks an HTML comment as a WorkBee directive.
const KEYWORD: &str = "workbee:";
/// Largest directive (comment included) that is parsed; larger comments stay plain text.
pub const MAX_DIRECTIVE_BYTES: usize = 8 * 1024;

/// Fields a directive may set. Anything else is ignored and reported.
const ALLOWED_FIELDS: [&str; 5] = ["tags", "workId", "projectId", "skills", "scopePaths"];

/// Tracking and per-turn data a directive asked for, before any session policy is applied.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PromptDirective {
    /// Opaque tracking tags; merged into the session's tags.
    pub tags: BTreeMap<String, String>,
    /// Tracking work id; persists for later turns.
    pub work_id: Option<String>,
    /// Tracking project id; persists for later turns.
    pub project_id: Option<String>,
    /// Explicit skills for this turn only.
    pub skills: Vec<String>,
    /// Requested write scope for this turn only; must narrow the session scope to apply.
    pub scope_paths: Option<Vec<String>>,
    /// Directive fields that were not applied, each with the reason (`field: reason`).
    pub ignored: Vec<String>,
}

/// A prompt split into the text the model sees and the directive it carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPrompt {
    /// Prompt text with the directive removed.
    pub text: String,
    /// Directive found at the start of the prompt, if any parsed.
    pub directive: Option<PromptDirective>,
    /// Problems that made a directive-looking prefix stay plain text.
    pub warnings: Vec<String>,
}

impl ParsedPrompt {
    fn plain(text: &str, warnings: Vec<String>) -> Self {
        Self {
            text: text.to_string(),
            directive: None,
            warnings,
        }
    }
}

/// Splits a leading `<!-- workbee: {...} -->` directive off `prompt`.
///
/// Only a comment at the very start (after whitespace) whose body starts with `workbee:` is a
/// directive. Any other comment, an unterminated or oversized one, or a body that is not a JSON
/// object leaves the prompt untouched.
pub fn parse_prompt(prompt: &str) -> ParsedPrompt {
    let leading = prompt.trim_start();
    let Some(after_open) = leading.strip_prefix(OPEN) else {
        return ParsedPrompt::plain(prompt, Vec::new());
    };
    let body_start = after_open.trim_start();
    let Some(json_and_rest) = body_start.strip_prefix(KEYWORD) else {
        return ParsedPrompt::plain(prompt, Vec::new());
    };

    // Measure from the comment start so the size bound covers the whole directive.
    let open_offset = leading.len() - after_open.len() - OPEN.len();
    let Some(close_rel) = json_and_rest.find(CLOSE) else {
        return ParsedPrompt::plain(
            prompt,
            vec!["workbee directive is not terminated with `-->`; kept as plain text".to_string()],
        );
    };
    let directive_end = leading.len() - json_and_rest.len() + close_rel + CLOSE.len();
    if directive_end - open_offset > MAX_DIRECTIVE_BYTES {
        return ParsedPrompt::plain(
            prompt,
            vec![format!(
                "workbee directive exceeds {MAX_DIRECTIVE_BYTES} bytes; kept as plain text"
            )],
        );
    }

    let raw_json = json_and_rest[..close_rel].trim();
    let object = match serde_json::from_str::<Value>(raw_json) {
        Ok(Value::Object(object)) => object,
        Ok(_) => {
            return ParsedPrompt::plain(
                prompt,
                vec!["workbee directive must be a JSON object; kept as plain text".to_string()],
            );
        }
        Err(err) => {
            return ParsedPrompt::plain(
                prompt,
                vec![format!(
                    "workbee directive is not valid JSON ({err}); kept as plain text"
                )],
            );
        }
    };

    ParsedPrompt {
        text: leading[directive_end..].trim().to_string(),
        directive: Some(directive_from_object(&object)),
        warnings: Vec::new(),
    }
}

fn directive_from_object(object: &Map<String, Value>) -> PromptDirective {
    let mut directive = PromptDirective::default();
    for (key, value) in object {
        if !ALLOWED_FIELDS.contains(&key.as_str()) {
            directive
                .ignored
                .push(format!("{key}: not settable from a prompt directive"));
            continue;
        }
        let applied = match key.as_str() {
            "tags" => string_map(value).map(|tags| directive.tags = tags),
            "workId" => non_empty_string(value).map(|id| directive.work_id = Some(id)),
            "projectId" => non_empty_string(value).map(|id| directive.project_id = Some(id)),
            "skills" => string_list(value).map(|skills| directive.skills = skills),
            "scopePaths" => string_list(value).map(|paths| directive.scope_paths = Some(paths)),
            _ => unreachable!("ALLOWED_FIELDS is exhaustive"),
        };
        if let Err(reason) = applied {
            directive.ignored.push(format!("{key}: {reason}"));
        }
    }
    directive
}

fn non_empty_string(value: &Value) -> Result<String, String> {
    match value.as_str().map(str::trim) {
        Some(text) if !text.is_empty() => Ok(text.to_string()),
        Some(_) => Err("must not be empty".to_string()),
        None => Err("must be a string".to_string()),
    }
}

fn string_list(value: &Value) -> Result<Vec<String>, String> {
    let Some(items) = value.as_array() else {
        return Err("must be an array of strings".to_string());
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let text = non_empty_string(item).map_err(|reason| format!("entries {reason}"))?;
        if seen.insert(text.clone()) {
            out.push(text);
        }
    }
    Ok(out)
}

fn string_map(value: &Value) -> Result<BTreeMap<String, String>, String> {
    let Some(object) = value.as_object() else {
        return Err("must be an object of string values".to_string());
    };
    object
        .iter()
        .map(|(key, value)| match value.as_str() {
            Some(text) => Ok((key.clone(), text.to_string())),
            None => Err(format!("value of '{key}' must be a string")),
        })
        .collect()
}

/// Glob metacharacters that make a pattern non-literal.
const GLOB_META: [char; 7] = ['*', '?', '[', ']', '{', '}', '!'];

/// Narrows `requested` against the session's `allowed` scope.
///
/// The check is deliberately conservative so it can never widen the write set:
///
/// - each requested entry must be a literal relative path, optionally ending in `/**`;
/// - a pattern is only emitted when an allowed entry provably matches everything it matches: the
///   literal path itself needs an equal allowed entry, `**`, or a strictly enclosing
///   `<literal prefix>/**`; a `<path>/**` subtree needs `**` or an allowed `<prefix>/**` with
///   `prefix` equal to or above `path` (note that `dir/**` does not match `dir` itself);
/// - an empty `allowed` scope means "no writes", so nothing can be narrowed from it.
///
/// A literal `dir` therefore becomes `["dir", "dir/**"]` when both are covered, or only the
/// covered half. Any entry that yields nothing rejects the whole request.
pub fn narrow_scope(allowed: &[String], requested: &[String]) -> Result<Vec<String>, String> {
    if allowed.is_empty() {
        return Err("the session has no write scope to narrow".to_string());
    }
    if requested.is_empty() {
        return Err("an empty scope cannot narrow the session scope".to_string());
    }
    let mut narrowed = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in requested {
        let entry = raw.trim();
        let base = literal_base(entry)?;
        let subtree = allowed.iter().any(|pattern| allows_subtree(pattern, &base));
        let mut expansions = Vec::with_capacity(2);
        if entry.ends_with("/**") {
            if subtree {
                expansions.push(format!("{base}/**"));
            }
        } else {
            if allowed.iter().any(|pattern| allows_path(pattern, &base)) {
                expansions.push(base.clone());
            }
            if subtree {
                expansions.push(format!("{base}/**"));
            }
        }
        if expansions.is_empty() {
            return Err(format!(
                "'{entry}' is not inside the session scope [{}]",
                allowed.join(", ")
            ));
        }
        for pattern in expansions {
            if seen.insert(pattern.clone()) {
                narrowed.push(pattern);
            }
        }
    }
    Ok(narrowed)
}

/// Returns the literal path of `entry` (without a trailing `/**`), rejecting anything else.
fn literal_base(entry: &str) -> Result<String, String> {
    let trimmed = entry.trim();
    let base = trimmed.strip_suffix("/**").unwrap_or(trimmed);
    let base = base
        .strip_prefix("./")
        .unwrap_or(base)
        .trim_end_matches('/');
    if base.is_empty() || base.contains('\0') {
        return Err(format!("'{entry}' is not a literal relative path"));
    }
    if base.contains(GLOB_META) {
        return Err(format!(
            "'{entry}' contains glob syntax; only literal paths may narrow the scope"
        ));
    }
    let path = Path::new(base);
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!(
            "'{entry}' must be a relative path without '.' or '..' segments"
        ));
    }
    Ok(base.to_string())
}

/// Returns the literal prefix of an allowed `<prefix>/**` pattern.
fn literal_prefix(pattern: &str) -> Option<&str> {
    pattern
        .strip_suffix("/**")
        .filter(|prefix| !prefix.is_empty() && !prefix.contains(GLOB_META))
}

/// Whether `path` lies strictly below `prefix`.
fn strictly_under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether the allowed `pattern` matches the literal path `path` itself.
fn allows_path(pattern: &str, path: &str) -> bool {
    pattern == path
        || pattern == "**"
        || literal_prefix(pattern).is_some_and(|prefix| strictly_under(path, prefix))
}

/// Whether the allowed `pattern` matches every path strictly below `path` (`<path>/**`).
fn allows_subtree(pattern: &str, path: &str) -> bool {
    pattern == "**"
        || literal_prefix(pattern)
            .is_some_and(|prefix| path == prefix || strictly_under(path, prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn a_leading_directive_is_parsed_and_stripped() {
        let parsed = parse_prompt(
            "  <!-- workbee: {\"tags\":{\"workId\":\"SW-42\"},\"scopePaths\":[\"src/auth\"],\
             \"skills\":[\"rust-idioms\"]} -->\nFix the login bug.",
        );
        assert_eq!(parsed.text, "Fix the login bug.");
        assert!(parsed.warnings.is_empty());
        let directive = parsed.directive.expect("directive");
        assert_eq!(
            directive.tags.get("workId").map(String::as_str),
            Some("SW-42")
        );
        assert_eq!(directive.scope_paths, Some(strings(&["src/auth"])));
        assert_eq!(directive.skills, strings(&["rust-idioms"]));
        assert!(directive.ignored.is_empty());
    }

    #[test]
    fn a_multi_line_directive_is_parsed() {
        let parsed = parse_prompt(
            "<!--\n  workbee: {\n    \"workId\": \"W-1\",\n    \"projectId\": \"P\"\n  }\n-->\nhi",
        );
        assert_eq!(parsed.text, "hi");
        let directive = parsed.directive.expect("directive");
        assert_eq!(directive.work_id.as_deref(), Some("W-1"));
        assert_eq!(directive.project_id.as_deref(), Some("P"));
    }

    #[test]
    fn escalation_fields_are_ignored_and_reported() {
        let parsed = parse_prompt(
            "<!-- workbee: {\"profile\":\"editor\",\"maxSteps\":999,\"timeoutSecs\":9999,\
             \"maxContextTokens\":1,\"useWorktree\":false,\"workId\":\"W\"} --> go",
        );
        assert_eq!(parsed.text, "go");
        let directive = parsed.directive.expect("directive");
        assert_eq!(directive.work_id.as_deref(), Some("W"));
        let mut ignored: Vec<&str> = directive
            .ignored
            .iter()
            .map(|entry| entry.split(':').next().unwrap_or_default())
            .collect();
        ignored.sort_unstable();
        assert_eq!(
            ignored,
            [
                "maxContextTokens",
                "maxSteps",
                "profile",
                "timeoutSecs",
                "useWorktree"
            ]
        );
    }

    #[test]
    fn wrong_types_for_allowed_fields_are_ignored_not_applied() {
        let parsed = parse_prompt(
            "<!-- workbee: {\"tags\":{\"a\":1},\"skills\":\"x\",\"workId\":\"\"} --> go",
        );
        let directive = parsed.directive.expect("directive");
        assert!(directive.tags.is_empty());
        assert!(directive.skills.is_empty());
        assert!(directive.work_id.is_none());
        assert_eq!(directive.ignored.len(), 3);
    }

    #[test]
    fn malformed_or_foreign_comments_stay_plain_text() {
        for prompt in [
            "<!-- workbee: {not json} --> do it",
            "<!-- workbee: [1,2] --> do it",
            "<!-- workbee: {\"workId\":\"W\"} do it",
        ] {
            let parsed = parse_prompt(prompt);
            assert_eq!(parsed.text, prompt);
            assert!(parsed.directive.is_none());
            assert_eq!(parsed.warnings.len(), 1, "{prompt}");
        }
        for prompt in [
            "<!-- just a comment --> do it",
            "do it <!-- workbee: {} -->",
        ] {
            let parsed = parse_prompt(prompt);
            assert_eq!(parsed.text, prompt);
            assert!(parsed.directive.is_none());
            assert!(parsed.warnings.is_empty());
        }
    }

    #[test]
    fn oversized_directives_stay_plain_text() {
        let prompt = format!(
            "<!-- workbee: {{\"workId\":\"{}\"}} --> go",
            "x".repeat(MAX_DIRECTIVE_BYTES)
        );
        let parsed = parse_prompt(&prompt);
        assert!(parsed.directive.is_none());
        assert_eq!(parsed.text, prompt);
        assert!(parsed.warnings[0].contains("exceeds"));
    }

    #[test]
    fn only_the_first_directive_is_consumed() {
        let parsed = parse_prompt("<!-- workbee: {} --><!-- workbee: {\"workId\":\"W\"} --> go");
        assert_eq!(parsed.text, "<!-- workbee: {\"workId\":\"W\"} --> go");
        assert_eq!(parsed.directive, Some(PromptDirective::default()));
    }

    #[test]
    fn narrowing_accepts_literal_subpaths_of_prefix_scopes() {
        assert_eq!(
            narrow_scope(&strings(&["src/**"]), &strings(&["src/auth"])).expect("narrow"),
            strings(&["src/auth", "src/auth/**"])
        );
        assert_eq!(
            narrow_scope(&strings(&["**"]), &strings(&["./docs/guide/**"])).expect("narrow"),
            strings(&["docs/guide/**"])
        );
        assert_eq!(
            narrow_scope(&strings(&["src/lib.rs"]), &strings(&["src/lib.rs"])).expect("narrow"),
            strings(&["src/lib.rs"])
        );
    }

    #[test]
    fn narrowing_rejects_anything_that_could_widen_the_scope() {
        let allowed = strings(&["src/**"]);
        for requested in [
            vec!["tests"],
            vec!["src/../tests"],
            vec!["/etc"],
            vec!["**"],
            vec!["src/*.rs"],
            vec!["srcx/a"],
            vec!["src/ok", "docs"],
        ] {
            assert!(
                narrow_scope(&allowed, &strings(&requested)).is_err(),
                "{requested:?} must be rejected"
            );
        }
        assert!(narrow_scope(&[], &strings(&["src"])).is_err());
        assert!(narrow_scope(&strings(&["src/**/*.rs"]), &strings(&["src/a.rs"])).is_err());
        assert!(narrow_scope(&allowed, &[]).is_err());
    }

    #[test]
    fn narrowing_never_adds_the_directory_a_subtree_scope_excludes() {
        // `out/**` matches nothing named exactly `out`, so the literal must not be granted.
        let allowed = strings(&["out/artifacts/**"]);
        assert_eq!(
            narrow_scope(&allowed, &strings(&["out/artifacts"])).expect("narrow"),
            strings(&["out/artifacts/**"])
        );
        assert_eq!(
            narrow_scope(&allowed, &strings(&["out/artifacts/x"])).expect("narrow"),
            strings(&["out/artifacts/x", "out/artifacts/x/**"])
        );
        assert!(narrow_scope(&allowed, &strings(&["out"])).is_err());
        // An exact file scope can be restated but never grows a subtree.
        assert_eq!(
            narrow_scope(&strings(&["a.txt"]), &strings(&["a.txt"])).expect("narrow"),
            strings(&["a.txt"])
        );
        assert!(narrow_scope(&strings(&["a.txt"]), &strings(&["a.txt/**"])).is_err());
    }

    /// Every path the narrowed scope lets the real policy engine write must also be writable
    /// under the original scope.
    #[test]
    fn narrowed_scopes_are_subsets_under_the_real_policy_engine() {
        use workbee_core::{PolicyConfig, PolicyEngine, PolicyProfile, PresetsConfig};

        let ws = tempfile::tempdir().expect("ws");
        let engine = |scope: &[String]| {
            PolicyEngine::new(PolicyConfig {
                profile: PolicyProfile::Editor,
                worktree_root: ws.path().to_path_buf(),
                scope_paths: scope.to_vec(),
                session_temp_dir: None,
                allow_in_place: true,
                allow_network: false,
                presets: PresetsConfig::default(),
                mcp_allowlist: BTreeSet::new(),
            })
            .expect("engine")
        };
        let probes = [
            "out",
            "out/artifacts",
            "out/artifacts/a.bin",
            "out/artifacts/x/y.bin",
            "src",
            "src/auth",
            "src/auth/login.rs",
            "src/lib.rs",
            "a.txt",
            "a.txt/b",
            "docs/guide.md",
        ];
        let cases: [(&[&str], &[&str]); 6] = [
            (&["out/artifacts/**"], &["out/artifacts"]),
            (&["out/artifacts/**"], &["out/artifacts/x"]),
            (&["src/**"], &["src/auth"]),
            (&["src/**"], &["src/auth/**", "src/lib.rs"]),
            (&["**"], &["docs", "a.txt"]),
            (&["a.txt"], &["a.txt"]),
        ];
        for (allowed, requested) in cases {
            let allowed = strings(allowed);
            let narrowed = narrow_scope(&allowed, &strings(requested)).expect("narrow");
            let (wide, narrow) = (engine(&allowed), engine(&narrowed));
            for probe in probes {
                let path = Path::new(probe);
                if narrow.check_write(path).is_ok() {
                    assert!(
                        wide.check_write(path).is_ok(),
                        "{narrowed:?} allows {probe} but {allowed:?} does not"
                    );
                }
            }
        }
    }

    #[test]
    fn narrowing_trims_entries_consistently() {
        assert_eq!(
            narrow_scope(&strings(&["src/lib.rs"]), &strings(&[" src/lib.rs "])).expect("narrow"),
            strings(&["src/lib.rs"])
        );
        assert_eq!(
            narrow_scope(&strings(&["src/**"]), &strings(&["src/auth/** "])).expect("narrow"),
            strings(&["src/auth/**"])
        );
    }
}
