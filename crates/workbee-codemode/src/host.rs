//! Async host tool callback trait injected into the Code Mode sandbox.
//!
//! `workbee-codemode` never reads files or spawns OS commands directly; callers
//! (Broker / Agent Loop in production, mock implementations in tests) supply a
//! [`HostTools`] implementation, while `workbee-codemode` enforces [`PolicyEngine`]
//! checks before every host invocation.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use workbee_core::PolicyEngine;

use crate::error::CodeModeError;

/// Boxed `Send` future returned by [`HostTools`] methods.
pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, CodeModeError>> + Send + 'a>>;

/// Arguments for `tools.readFile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadFileRequest {
    pub path: String,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub end_line: Option<usize>,
}

/// Arguments for `tools.readFiles`.
///
/// Each entry is exactly one [`ReadFileRequest`], so a batch read answers with the same fields a
/// single `tools.readFile` call would, in request order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadFilesRequest {
    pub requests: Vec<ReadFileRequest>,
}

/// Arguments for `tools.searchText`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchTextRequest {
    pub query: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default)]
    pub max_results: Option<usize>,
    /// Lines of context kept before and after every hit.
    #[serde(default)]
    pub context_lines: Option<usize>,
    /// Return only the paths that contain at least one match.
    #[serde(default)]
    pub files_only: bool,
    /// Match case-sensitively; the default is case-insensitive.
    #[serde(default)]
    pub case_sensitive: bool,
    /// Let the pattern span line breaks.
    #[serde(default)]
    pub multiline: bool,
}

/// Arguments for `tools.getOutline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetOutlineRequest {
    pub path: String,
}

/// Arguments for `tools.findSymbols`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FindSymbolsRequest {
    pub query: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub glob: Option<String>,
    /// Restrict hits to one normalized kind (`function`, `method`, `struct`, `class`, ...).
    #[serde(default)]
    pub kind: Option<String>,
}

/// Arguments for `tools.listFiles`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListFilesRequest {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default)]
    pub max_results: Option<usize>,
    /// List files that ignore rules (`.gitignore`, `.ignore`, git exclude) would hide.
    /// `.git/`, sensitive paths and symlinks stay excluded either way.
    #[serde(default)]
    pub include_ignored: bool,
}

/// Arguments for `tools.readSkill`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadSkillRequest {
    pub name: String,
}

/// Arguments for `tools.readSpill`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadSpillRequest {
    pub id: String,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub end_line: Option<usize>,
    /// Read only the last N lines of the spill; mutually exclusive with
    /// `start_line`/`end_line` and with `query`.
    #[serde(default)]
    pub tail_lines: Option<usize>,
    /// Search the spill for lines matching this pattern; when `regex` is false
    /// (the default) the pattern is a literal substring matched
    /// case-insensitively unless `case_sensitive` is set.
    #[serde(default)]
    pub query: Option<String>,
    /// Lines of context kept before and after every search hit (search mode only).
    #[serde(default)]
    pub context_lines: Option<usize>,
    /// Maximum number of search hits to return (search mode only).
    #[serde(default)]
    pub max_results: Option<usize>,
    /// Match the search query case-sensitively; the default is case-insensitive.
    #[serde(default)]
    pub case_sensitive: bool,
    /// Treat the search query as a regular expression instead of a literal substring.
    #[serde(default)]
    pub regex: bool,
}

/// Arguments for `tools.gitDiff`.
///
/// `path` narrows the diff to one workspace path, `staged` compares the index against `base`
/// (or `HEAD`) instead of the working tree, and `base` is any revision accepted by git.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitDiffRequest {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub staged: bool,
    #[serde(default)]
    pub base: Option<String>,
}

/// Arguments for `tools.gitLog`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitLogRequest {
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub path: Option<String>,
}

/// Arguments for `tools.gitShow`.
///
/// Without `path`, the call inspects one commit (metadata plus diff) and must not carry a line
/// range. With `path`, it reads that path as it existed at `rev`; `start_line`/`end_line` then
/// slice the historical contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitShowRequest {
    pub rev: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub end_line: Option<usize>,
}

/// Treats a missing optional object argument (`undefined` / `null`) as `{}`.
fn optional_object_args(args: Value) -> Value {
    if args.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        args
    }
}

/// Validates a git revision argument that is forwarded as a single positional argument.
///
/// A leading `-` would let the value be parsed as a git option (for example
/// `--output=<file>`), and whitespace or control characters could smuggle extra arguments, so
/// both are rejected before the revision ever reaches the command line.
pub fn validate_git_revision(revision: &str) -> Result<(), String> {
    let trimmed = revision.trim();
    if trimmed.is_empty() {
        return Err("base must not be empty".to_string());
    }
    if trimmed.len() > 200 {
        return Err("base is too long (max 200 bytes)".to_string());
    }
    if trimmed.starts_with('-') {
        return Err("base must not start with '-'".to_string());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("base must not contain whitespace or control characters".to_string());
    }
    Ok(())
}

/// Validates a revision that must name a commit itself.
///
/// Applies every [`validate_git_revision`] rule and additionally rejects `:`: a colon would turn
/// the value into an object spec such as `HEAD:.env` or `:0:.env`, letting the caller address a
/// blob or index entry directly instead of a commit. Both forms stay refused even though the
/// broker resolves the value with `rev-parse --verify <rev>^{commit}`.
pub fn validate_git_commit_rev(revision: &str) -> Result<(), String> {
    validate_git_revision(revision)?;
    if revision.trim().contains(':') {
        return Err("revision must not contain ':'".to_string());
    }
    Ok(())
}

/// Arguments for `tools.applyPatch`.
///
/// `path` pins a headerless or single-file patch to one target. Omit it for a standard multi-file
/// unified diff: every file named by the patch headers is validated before anything is written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyPatchRequest {
    #[serde(default)]
    pub path: String,
    pub patch: String,
}

/// One replacement inside a multi-edit `tools.editFile` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditOperation {
    pub old_text: String,
    #[serde(default)]
    pub new_text: String,
    #[serde(default)]
    pub replace_all: bool,
    /// 1-based line the match is expected to start on; a mismatch fails the whole call instead of
    /// silently editing a different occurrence.
    #[serde(default)]
    pub expected_line: Option<usize>,
}

/// Arguments for `tools.editFile`.
///
/// Either the legacy single replacement (`oldText`/`newText`, where an empty `oldText` creates or
/// overwrites a file) or `edits`, an atomic batch applied in order to the running text. Every edit
/// is applied in memory and the file is written once, so a failing edit leaves it untouched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditFileRequest {
    pub path: String,
    #[serde(default)]
    pub old_text: String,
    #[serde(default)]
    pub new_text: String,
    #[serde(default)]
    pub replace_all: bool,
    /// 1-based line anchor for the legacy single replacement.
    #[serde(default)]
    pub expected_line: Option<usize>,
    #[serde(default)]
    pub edits: Option<Vec<EditOperation>>,
}

/// Arguments for `tools.gitRestore`.
///
/// `path` names the single scoped file to restore; `source` optionally names the commit to
/// restore it from and defaults to `HEAD` on the broker side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitRestoreRequest {
    pub path: String,
    #[serde(default)]
    pub source: Option<String>,
}

/// Arguments for `tools.writeFile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteFileRequest {
    pub path: String,
    pub content: String,
}

/// Arguments for `tools.deleteFile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteFileRequest {
    pub path: String,
}

/// Arguments for `tools.moveFile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveFileRequest {
    pub from: String,
    pub to: String,
}

/// Arguments for `tools.runPreset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunPresetRequest {
    pub preset: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// Arguments for `tools.publishPr`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishPrRequest {
    pub commit_message: String,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    /// Push target branch; defaults to the branch the session is bound to.
    #[serde(default)]
    pub branch_name: Option<String>,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub draft: Option<bool>,
}
/// Runner identifiers accepted by `tools.diagnostics` (stateless, no LSP daemon).
pub const DIAGNOSTICS_RUNNERS: [&str; 10] = [
    "cargo", "tsc", "ruff", "mypy", "go", "eslint", "biome", "gradle", "mvn", "swift",
];

/// Arguments for `tools.diagnostics` (optional fields).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiagnosticsRequest {
    #[serde(default)]
    pub runner: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub include_warnings: Option<bool>,
    #[serde(default)]
    pub max_diagnostics: Option<usize>,
}

/// One file section of a unified diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchSection {
    /// Target path named by the section headers (`a/` / `b/` prefixes stripped). `None` means a
    /// headerless patch whose target comes from [`ApplyPatchRequest::path`].
    pub target: Option<String>,
    /// Whether the section creates a new file (`--- /dev/null` or `new file mode`).
    pub creates_file: bool,
    /// Whether the section deletes its file (`+++ /dev/null` or `deleted file mode`).
    pub deletes_file: bool,
    /// Whether the section carries at least one `@@` hunk.
    pub has_hunk: bool,
    /// The section's own diff text, headers included, ready for the single-file patch applier.
    pub text: String,
}

/// Accumulates one [`PatchSection`] while splitting a patch.
#[derive(Debug, Default)]
struct SectionBuilder {
    target: Option<String>,
    creates_file: bool,
    deletes_file: bool,
    has_file_headers: bool,
    has_hunk: bool,
    text: String,
}

impl SectionBuilder {
    fn push_line(&mut self, line: &str) {
        self.text.push_str(line);
        self.text.push('\n');
    }

    fn header_pair(&mut self, minus: &str, plus: &str) {
        let minus_path = minus.strip_prefix("--- ").map(clean_header_path);
        let plus_path = plus.strip_prefix("+++ ").map(clean_header_path);
        if minus_path == Some("/dev/null") {
            self.creates_file = true;
        }
        if plus_path == Some("/dev/null") {
            self.deletes_file = true;
        }
        // The `+++` side names the target; a deletion keeps the `---` path so the caller still
        // validates and reports the file that disappears.
        if let Some(path) = plus_path
            .filter(|path| *path != "/dev/null")
            .or(minus_path.filter(|path| *path != "/dev/null"))
        {
            self.target = Some(path.to_string());
        }
        self.has_file_headers = true;
    }

    fn finish(self) -> PatchSection {
        PatchSection {
            target: self.target,
            creates_file: self.creates_file,
            deletes_file: self.deletes_file,
            has_hunk: self.has_hunk,
            text: self.text,
        }
    }
}

/// Parses `(old_count, new_count)` from a `@@ -a,b +c,d @@` hunk header (count defaults to 1).
fn parse_hunk_counts(header: &str) -> Option<(usize, usize)> {
    let rest = header.strip_prefix("@@")?.trim_start();
    let mut parts = rest.split(' ');
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let count = |spec: &str| -> usize {
        spec.split_once(',')
            .map(|(_, count)| count)
            .unwrap_or("1")
            .parse()
            .unwrap_or(1)
    };
    Some((count(old), count(new)))
}

/// Splits a unified diff into per-file sections.
///
/// A section starts at a `diff --git` header or at a `---`/`+++` pair that follows a completed
/// section, so model-generated multi-file diffs without `diff --git` lines split correctly.
/// Hunk lengths come from the `@@` counts, which is what keeps a removed line that merely starts
/// with `--` from being mistaken for a file header. Text before the first section header is
/// preamble and is ignored; a patch with no file header stays one headerless section, preserving
/// the legacy single-file `applyPatch` behaviour.
pub fn split_patch_sections(patch: &str) -> Vec<PatchSection> {
    let lines: Vec<&str> = patch.lines().collect();
    let mut sections: Vec<PatchSection> = Vec::new();
    let mut current: Option<SectionBuilder> = None;
    // Remaining (old, new) lines of the hunk being consumed; `None` outside a hunk.
    let mut remaining: Option<(usize, usize)> = None;
    let mut idx = 0usize;

    fn flush(current: &mut Option<SectionBuilder>, sections: &mut Vec<PatchSection>) {
        if let Some(section) = current.take() {
            sections.push(section.finish());
        }
    }

    while idx < lines.len() {
        let line = lines[idx];

        if line.starts_with("diff --git ") {
            flush(&mut current, &mut sections);
            remaining = None;
            let mut section = SectionBuilder {
                target: git_header_target(line),
                ..SectionBuilder::default()
            };
            section.push_line(line);
            current = Some(section);
            idx += 1;
            continue;
        }

        let in_hunk = remaining.is_some();
        let next = lines.get(idx + 1).copied();
        let is_header_pair =
            !in_hunk && line.starts_with("--- ") && next.is_some_and(|n| n.starts_with("+++ "));

        if is_header_pair {
            let plus = next.expect("file pair has a +++ line");
            match current.as_mut() {
                // Headers directly following `diff --git`/`index` belong to that section.
                Some(section) if !section.has_file_headers && !section.has_hunk => {
                    section.header_pair(line, plus);
                    section.push_line(line);
                    section.push_line(plus);
                }
                _ => {
                    flush(&mut current, &mut sections);
                    let mut section = SectionBuilder::default();
                    section.header_pair(line, plus);
                    section.push_line(line);
                    section.push_line(plus);
                    current = Some(section);
                }
            }
            idx += 2;
            continue;
        }

        if line.starts_with("@@") {
            if let Some(section) = current.as_mut() {
                section.has_hunk = true;
                section.push_line(line);
            }
            remaining = parse_hunk_counts(line).filter(|(old, new)| *old > 0 || *new > 0);
            idx += 1;
            continue;
        }

        if let Some((old, new)) = remaining.as_mut() {
            if let Some(section) = current.as_mut() {
                section.push_line(line);
            }
            match line.chars().next() {
                Some('-') => *old = old.saturating_sub(1),
                Some('+') => *new = new.saturating_sub(1),
                Some('\\') => {}
                // Context lines, including unprefixed blank lines.
                _ => {
                    *old = old.saturating_sub(1);
                    *new = new.saturating_sub(1);
                }
            }
            if *old == 0 && *new == 0 {
                remaining = None;
            }
            idx += 1;
            continue;
        }

        // Outside any hunk: keep the current section's metadata lines and, for a headerless
        // patch, the raw lines that form its implicit hunk. Trailing prose, fences, blank lines
        // and `\ No newline` markers are dropped so they never leak into a hunk.
        if let Some(section) = current.as_mut() {
            if line.starts_with("new file mode ") {
                section.creates_file = true;
            }
            if line.starts_with("deleted file mode ") {
                section.deletes_file = true;
            }
            let metadata_line = line.starts_with("index ")
                || line.starts_with("new file mode ")
                || line.starts_with("deleted file mode ");
            if metadata_line || (!section.has_hunk && !section.has_file_headers) {
                section.push_line(line);
            }
        }
        idx += 1;
    }

    flush(&mut current, &mut sections);
    if sections.is_empty() && !patch.trim().is_empty() {
        sections.push(PatchSection {
            target: None,
            creates_file: false,
            deletes_file: false,
            has_hunk: false,
            text: patch.to_string(),
        });
    }
    sections
}

/// Extracts the target path from a `diff --git a/<path> b/<path>` header line.
fn git_header_target(line: &str) -> Option<String> {
    let rest = line.strip_prefix("diff --git ")?;
    // The `b/` side is authoritative (it names the post-image, including renames).
    let path = match rest.rsplit_once(" b/") {
        Some((_, path)) => path,
        None => rest.split_whitespace().nth(1)?,
    };
    Some(strip_diff_prefix(path).to_string())
}

/// Trims a traditional diff timestamp and strips a leading `a/` or `b/` prefix.
fn clean_header_path(raw: &str) -> &str {
    let path = raw.split('\t').next().unwrap_or(raw).trim();
    strip_diff_prefix(path)
}

/// Strips a leading `a/` or `b/` diff prefix (not a bare `a`/`b` directory name).
fn strip_diff_prefix(path: &str) -> &str {
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path)
}

/// Returns every distinct target path named by the file headers of `patch`, in patch order.
pub fn patch_target_paths(patch: &str) -> Vec<String> {
    let mut targets: Vec<String> = Vec::new();
    for section in split_patch_sections(patch) {
        if let Some(target) = section.target
            && !targets.contains(&target)
        {
            targets.push(target);
        }
    }
    targets
}

/// Language whose declarations [`parse_outline`] understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlineLanguage {
    Rust,
    TypeScript,
    JavaScript,
    Python,
    Go,
    Swift,
    Java,
    Kotlin,
    Cpp,
    CSharp,
}

impl OutlineLanguage {
    /// Detects the language from a file path's extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "tsx" | "mts" | "cts" => Some(Self::TypeScript),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            "py" | "pyi" => Some(Self::Python),
            "go" => Some(Self::Go),
            "swift" => Some(Self::Swift),
            "java" => Some(Self::Java),
            "kt" | "kts" => Some(Self::Kotlin),
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" => Some(Self::Cpp),
            "cs" => Some(Self::CSharp),
            _ => None,
        }
    }

    /// Stable lowercase name reported in tool results.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Go => "go",
            Self::Swift => "swift",
            Self::Java => "java",
            Self::Kotlin => "kotlin",
            Self::Cpp => "cpp",
            Self::CSharp => "csharp",
        }
    }
}

/// One entry of a structured file outline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineSymbol {
    /// Declared identifier (`impl` uses its target type name).
    pub name: String,
    /// Normalized declaration kind (`function`, `method`, `struct`, `class`, ...).
    pub kind: String,
    /// 1-based line the declaration starts on.
    pub line: usize,
    /// 1-based line the declaration's body ends on (equal to `line` for bodyless declarations).
    pub end_line: usize,
    /// Innermost enclosing declaration, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
}

/// Kind of a declaration that can contain methods/properties.
fn is_type_container_kind(kind: &str) -> bool {
    matches!(
        kind,
        "impl"
            | "trait"
            | "class"
            | "struct"
            | "enum"
            | "interface"
            | "protocol"
            | "extension"
            | "object"
            | "union"
            | "record"
            | "annotation"
    )
}

/// One declaration found on a line, before its extent and container are resolved.
#[derive(Debug, Clone)]
struct RawDecl {
    name: String,
    kind: &'static str,
    /// Container established by syntax alone (a Go receiver type), not by nesting.
    container: Option<String>,
}

impl RawDecl {
    fn new(name: &str, kind: &'static str) -> Self {
        Self {
            name: name.to_string(),
            kind,
            container: None,
        }
    }
}

/// One declaration with its resolved line range.
#[derive(Debug, Clone)]
struct RawSymbol {
    name: String,
    kind: &'static str,
    line: usize,
    end_line: usize,
    /// Brace depth of the symbol's body, when it has one.
    body_depth: Option<usize>,
    container_hint: Option<String>,
}

/// Parses a structured outline out of `text`.
///
/// The parser is deliberately lightweight: it masks comments and string contents, then follows
/// each language's declaration keywords and brace (or indentation) structure. It never executes
/// or fully parses the file, so it stays fast on large sources while still giving exact line
/// ranges for every declaration it reports.
pub fn parse_outline(text: &str, language: OutlineLanguage) -> Vec<OutlineSymbol> {
    let masked = mask_source(text, language);
    let masked_lines: Vec<&str> = masked.lines().collect();
    let raw = match language {
        OutlineLanguage::Python => python_symbols(&masked_lines),
        _ => {
            let index = BraceIndex::new(&masked);
            brace_symbols(&masked_lines, &index, language)
        }
    };
    finalize_outline(raw)
}

/// Returns a copy of `text` with comments and string contents replaced by spaces.
///
/// Line breaks are preserved, so the masked text has exactly the same lines as the original. The
/// mask is what keeps the outline scanner from mistaking a `{` inside a string, or a commented-out
/// `fn`, for real structure.
fn mask_source(text: &str, language: OutlineLanguage) -> String {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        LineComment,
        BlockComment {
            depth: usize,
        },
        Str {
            quote: char,
            escapes: bool,
        },
        TripleStr {
            quote: char,
        },
        RawStr {
            hashes: usize,
        },
        VerbatimStr,
        CppRaw {
            delim: [u8; 16],
            len: usize,
            progress: usize,
        },
        Backtick,
    }

    let rust = language == OutlineLanguage::Rust;
    let char_literal_langs = matches!(
        language,
        OutlineLanguage::Java
            | OutlineLanguage::Kotlin
            | OutlineLanguage::CSharp
            | OutlineLanguage::Cpp
    );
    let python = language == OutlineLanguage::Python;
    let nested_comments = matches!(language, OutlineLanguage::Rust | OutlineLanguage::Swift);
    let backtick_strings = matches!(
        language,
        OutlineLanguage::Go | OutlineLanguage::JavaScript | OutlineLanguage::TypeScript
    );
    let single_quote_string = matches!(
        language,
        OutlineLanguage::Python
            | OutlineLanguage::Go
            | OutlineLanguage::JavaScript
            | OutlineLanguage::TypeScript
    );
    let triple_quote_strings = matches!(
        language,
        OutlineLanguage::Python
            | OutlineLanguage::Java
            | OutlineLanguage::Kotlin
            | OutlineLanguage::CSharp
    );

    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut state = State::Normal;
    while let Some(ch) = chars.next() {
        match state {
            State::Normal => {
                if python && ch == '#' {
                    out.push(' ');
                    state = State::LineComment;
                } else if ch == '/' && chars.peek() == Some(&'/') {
                    chars.next();
                    out.push_str("  ");
                    state = State::LineComment;
                } else if ch == '/' && chars.peek() == Some(&'*') {
                    chars.next();
                    out.push_str("  ");
                    state = State::BlockComment { depth: 1 };
                } else if language == OutlineLanguage::CSharp && matches!(ch, '@' | '$') {
                    // C# verbatim (@"...", $@"...") and raw ($"""...""") string prefixes.
                    let mut look = chars.clone();
                    let mut prefix_len = 1usize;
                    let mut seen_at = ch == '@';
                    loop {
                        match look.peek() {
                            Some('$') => {
                                look.next();
                                prefix_len += 1;
                            }
                            Some('@') if !seen_at => {
                                look.next();
                                prefix_len += 1;
                                seen_at = true;
                            }
                            _ => break,
                        }
                    }
                    if look.peek() == Some(&'"') {
                        let mut quote_look = look.clone();
                        quote_look.next();
                        let second = quote_look.next();
                        let third = quote_look.next();
                        let triple = second == Some('"') && third == Some('"');
                        for _ in 1..prefix_len {
                            chars.next();
                            out.push(' ');
                        }
                        chars.next();
                        out.push(' ');
                        if triple {
                            chars.next();
                            chars.next();
                            out.push_str("  ");
                            state = State::TripleStr { quote: '"' };
                        } else if seen_at {
                            state = State::VerbatimStr;
                        } else {
                            state = State::Str {
                                quote: '"',
                                escapes: true,
                            };
                        }
                    } else {
                        out.push(ch);
                    }
                } else if ch == '"' {
                    if triple_quote_strings && chars.peek() == Some(&'"') {
                        let mut look = chars.clone();
                        look.next();
                        if look.peek() == Some(&'"') {
                            chars.next();
                            chars.next();
                            out.push_str("   ");
                            state = State::TripleStr { quote: '"' };
                            continue;
                        }
                    }
                    out.push(' ');
                    state = State::Str {
                        quote: '"',
                        escapes: true,
                    };
                } else if ch == '\'' {
                    if python {
                        if chars.peek() == Some(&'\'') {
                            let mut look = chars.clone();
                            look.next();
                            if look.peek() == Some(&'\'') {
                                chars.next();
                                chars.next();
                                out.push_str("   ");
                                state = State::TripleStr { quote: '\'' };
                                continue;
                            }
                        }
                        out.push(' ');
                        state = State::Str {
                            quote: '\'',
                            escapes: true,
                        };
                    } else if rust || char_literal_langs {
                        // `'a'` is a char literal, `'a` is a lifetime: only mask the former.
                        if rust_char_literal(&mut chars) {
                            out.push(' ');
                            state = State::Str {
                                quote: '\'',
                                escapes: true,
                            };
                        } else {
                            out.push('\'');
                        }
                    } else if single_quote_string {
                        out.push(' ');
                        state = State::Str {
                            quote: '\'',
                            escapes: true,
                        };
                    } else {
                        out.push('\'');
                    }
                } else if ch == '`' && backtick_strings {
                    out.push(' ');
                    state = State::Backtick;
                } else if language == OutlineLanguage::Cpp && matches!(ch, 'R' | 'u' | 'U' | 'L') {
                    let mut look = chars.clone();
                    let mut steps = 0usize;
                    while matches!(look.peek(), Some('u' | 'U' | 'L' | '8')) {
                        look.next();
                        steps += 1;
                    }
                    let mut delim = [0u8; 16];
                    let mut delim_len = 0usize;
                    let mut valid = false;
                    if look.peek() == Some(&'R') {
                        look.next();
                        if look.peek() == Some(&'"') {
                            look.next();
                            valid = true;
                            while let Some(&next) = look.peek() {
                                if next == '(' {
                                    break;
                                }
                                if !next.is_ascii()
                                    || next.is_whitespace()
                                    || next == ')'
                                    || next == '\\'
                                    || delim_len >= 16
                                {
                                    valid = false;
                                    break;
                                }
                                delim[delim_len] = next as u8;
                                delim_len += 1;
                                look.next();
                            }
                            if look.peek() != Some(&'(') {
                                valid = false;
                            }
                        }
                    }
                    if valid {
                        for _ in 0..steps {
                            chars.next();
                            out.push(' ');
                        }
                        chars.next();
                        out.push(' ');
                        chars.next();
                        out.push(' ');
                        for _ in 0..=delim_len {
                            chars.next();
                            out.push(' ');
                        }
                        state = State::CppRaw {
                            delim,
                            len: delim_len,
                            progress: 0,
                        };
                    } else {
                        out.push(ch);
                    }
                } else if rust && matches!(ch, 'r' | 'b' | 'c') {
                    // Raw string prefix: `r"..."`, `r#"..."#`, `br#"..."#`, `cr"..."`.
                    let mut look = chars.clone();
                    let mut hashes = 0usize;
                    while look.peek() == Some(&'#') {
                        look.next();
                        hashes += 1;
                    }
                    if look.peek() == Some(&'"') {
                        for _ in 0..hashes {
                            chars.next();
                            out.push(' ');
                        }
                        chars.next();
                        out.push(' ');
                        if hashes == 0 {
                            state = State::Str {
                                quote: '"',
                                escapes: true,
                            };
                        } else {
                            state = State::RawStr { hashes };
                        }
                    } else {
                        out.push(ch);
                    }
                } else {
                    out.push(ch);
                }
            }
            State::LineComment => {
                if ch == '\n' {
                    out.push('\n');
                    state = State::Normal;
                } else {
                    out.push(' ');
                }
            }
            State::BlockComment { depth } => {
                if ch == '\n' {
                    out.push('\n');
                } else if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    out.push_str("  ");
                    state = if depth == 1 {
                        State::Normal
                    } else {
                        State::BlockComment { depth: depth - 1 }
                    };
                } else if nested_comments && ch == '/' && chars.peek() == Some(&'*') {
                    chars.next();
                    out.push_str("  ");
                    state = State::BlockComment { depth: depth + 1 };
                } else {
                    out.push(' ');
                }
            }
            State::Str { quote, escapes } => {
                if ch == '\n' {
                    // Unterminated string: recover at the line break instead of masking the file.
                    out.push('\n');
                    state = State::Normal;
                } else if escapes && ch == '\\' {
                    out.push(' ');
                    if let Some(next) = chars.next() {
                        out.push(if next == '\n' { '\n' } else { ' ' });
                    }
                } else if ch == quote {
                    out.push(' ');
                    state = State::Normal;
                } else {
                    out.push(' ');
                }
            }
            State::TripleStr { quote } => {
                if ch == '\n' {
                    out.push('\n');
                } else if ch == quote && chars.peek() == Some(&quote) {
                    let mut look = chars.clone();
                    look.next();
                    if look.peek() == Some(&quote) {
                        chars.next();
                        chars.next();
                        out.push_str("   ");
                        state = State::Normal;
                    } else {
                        out.push(' ');
                    }
                } else {
                    out.push(' ');
                }
            }
            State::RawStr { hashes } => {
                if ch == '\n' {
                    out.push('\n');
                } else if ch == '"' {
                    let mut look = chars.clone();
                    let mut seen = 0usize;
                    while seen < hashes && look.peek() == Some(&'#') {
                        look.next();
                        seen += 1;
                    }
                    if seen == hashes {
                        for _ in 0..hashes {
                            chars.next();
                        }
                        out.push(' ');
                        for _ in 0..hashes {
                            out.push(' ');
                        }
                        state = State::Normal;
                    } else {
                        out.push(' ');
                    }
                } else {
                    out.push(' ');
                }
            }
            State::VerbatimStr => {
                if ch == '\n' {
                    out.push('\n');
                } else if ch == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        out.push_str("  ");
                    } else {
                        out.push(' ');
                        state = State::Normal;
                    }
                } else {
                    out.push(' ');
                }
            }
            State::CppRaw {
                delim,
                len,
                progress,
            } => {
                if ch == '\n' {
                    out.push('\n');
                    state = State::CppRaw {
                        delim,
                        len,
                        progress: 0,
                    };
                } else {
                    let byte = if ch.is_ascii() { ch as u8 } else { 0 };
                    let expected = if progress == 0 {
                        b')'
                    } else if progress <= len {
                        delim[progress - 1]
                    } else {
                        b'"'
                    };
                    out.push(' ');
                    if byte == expected {
                        let progress = progress + 1;
                        state = if progress == len + 2 {
                            State::Normal
                        } else {
                            State::CppRaw {
                                delim,
                                len,
                                progress,
                            }
                        };
                    } else {
                        state = State::CppRaw {
                            delim,
                            len,
                            progress: if ch == ')' { 1 } else { 0 },
                        };
                    }
                }
            }
            State::Backtick => {
                if ch == '\n' {
                    out.push('\n');
                } else if ch == '`' {
                    out.push(' ');
                    state = State::Normal;
                } else {
                    out.push(' ');
                }
            }
        }
    }
    out
}

/// Returns whether the `'` just consumed opens a Rust char literal rather than a lifetime.
fn rust_char_literal(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> bool {
    let mut look = chars.clone();
    match look.next() {
        // Escapes (`'\n'`, `'\''`) only occur in char literals.
        Some('\\') => true,
        Some(_) => look.next() == Some('\''),
        None => false,
    }
}

/// Returns the first whitespace-delimited identifier of `input` and the remaining text.
fn take_ident(input: &str) -> Option<(&str, &str)> {
    let input = input.trim_start();
    let mut chars = input.char_indices();
    let (_, first) = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return None;
    }
    let mut end = first.len_utf8();
    for (index, ch) in chars {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' {
            end = index + ch.len_utf8();
        } else {
            break;
        }
    }
    Some((&input[..end], &input[end..]))
}

/// Strips `keyword` from the start of `line` when it is a whole word.
fn strip_keyword<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(keyword)?;
    match rest.chars().next() {
        None => Some(rest),
        Some(ch) if ch.is_whitespace() || matches!(ch, '<' | '(' | '!' | ':' | '{' | '[') => {
            Some(rest)
        }
        _ => None,
    }
}

/// Width of the leading whitespace of `line` (a tab counts as four columns).
fn indent_width(line: &str) -> usize {
    let mut width = 0;
    for ch in line.chars() {
        match ch {
            ' ' => width += 1,
            '\t' => width += 4,
            _ => break,
        }
    }
    width
}

/// Brace pairing and per-line depths of a masked source text.
struct BraceIndex<'a> {
    masked: &'a str,
    line_starts: Vec<usize>,
    line_depths: Vec<usize>,
    pairs: std::collections::HashMap<usize, usize>,
}

impl<'a> BraceIndex<'a> {
    fn new(masked: &'a str) -> Self {
        let bytes = masked.as_bytes();
        let mut line_starts = vec![0usize];
        for (index, byte) in bytes.iter().enumerate() {
            if *byte == b'\n' {
                line_starts.push(index + 1);
            }
        }
        let mut line_depths = vec![0usize; line_starts.len()];
        let mut pairs = std::collections::HashMap::new();
        let mut stack: Vec<usize> = Vec::new();
        let mut depth = 0usize;
        let mut line = 0usize;
        for (index, byte) in bytes.iter().enumerate() {
            if *byte == b'\n' {
                line += 1;
                if line < line_depths.len() {
                    line_depths[line] = depth;
                }
                continue;
            }
            match byte {
                b'{' => {
                    stack.push(index);
                    depth += 1;
                }
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if let Some(open) = stack.pop() {
                        pairs.insert(open, index);
                    }
                }
                _ => {}
            }
        }
        Self {
            masked,
            line_starts,
            line_depths,
            pairs,
        }
    }

    fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    fn line_of(&self, offset: usize) -> usize {
        match self.line_starts.binary_search(&offset) {
            Ok(line) => line,
            Err(next) => next.saturating_sub(1),
        }
    }

    /// Brace depth at `offset` (0 for offsets before any opening brace).
    fn depth_at(&self, offset: usize) -> usize {
        let line = self.line_of(offset);
        let start = self.line_starts[line];
        let mut depth = self.line_depths[line];
        for byte in self.masked[start..offset].bytes() {
            match byte {
                b'{' => depth += 1,
                b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        depth
    }
}

/// Line range of a declaration that starts at `from_line`.
struct DeclExtent {
    end_line: usize,
    body_depth: Option<usize>,
}

/// Finds where the declaration on `from_line` ends.
///
/// The declaration ends at its matching closing brace, at the first top-level semicolon, or at the
/// last line before a fresh statement when it has neither (a bodyless protocol requirement). Lines
/// are followed across a signature only while brackets are unbalanced or the text clearly
/// continues (`where`, a trailing `=`, an opening brace on the next line).
fn declaration_extent(
    index: &BraceIndex<'_>,
    masked_lines: &[&str],
    from_line: usize,
    language: OutlineLanguage,
) -> DeclExtent {
    let mut parens: i32 = 0;
    let mut last_line = from_line;
    for (line_idx, line) in masked_lines.iter().enumerate().skip(from_line) {
        for (column, ch) in line.char_indices() {
            match ch {
                '(' | '[' => parens += 1,
                ')' | ']' => parens = (parens - 1).max(0),
                '{' if parens == 0 => {
                    let offset = index.line_starts[line_idx] + column;
                    let end_line = index
                        .pairs
                        .get(&offset)
                        .map(|close| index.line_of(*close))
                        .unwrap_or_else(|| index.line_count().saturating_sub(1));
                    return DeclExtent {
                        end_line: end_line.max(line_idx),
                        body_depth: Some(index.depth_at(offset) + 1),
                    };
                }
                ';' if parens == 0 => {
                    return DeclExtent {
                        end_line: line_idx,
                        body_depth: None,
                    };
                }
                _ => {}
            }
        }
        last_line = line_idx;
        if line_idx + 1 >= masked_lines.len() {
            break;
        }
        if parens > 0 {
            continue;
        }
        let trimmed_end = line.trim_end();
        let trailing_continuation = matches!(
            trimmed_end.chars().last(),
            Some(',' | '(' | '[' | '<' | '=' | ':' | '|' | '&' | '+' | '\\')
        ) || trimmed_end.ends_with("->")
            || trimmed_end.ends_with("where");
        let next = masked_lines[line_idx + 1].trim_start();
        let leading_continuation = next.starts_with('{')
            || (matches!(language, OutlineLanguage::Cpp | OutlineLanguage::CSharp)
                && (next.starts_with("public:")
                    || next.starts_with("private:")
                    || next.starts_with("protected:")))
            || next.starts_with("where")
            || next.starts_with("->")
            || next.starts_with("extends")
            || next.starts_with("implements");
        if !trailing_continuation && !leading_continuation {
            break;
        }
        if line_idx - from_line >= 12 {
            break;
        }
    }
    DeclExtent {
        end_line: last_line,
        body_depth: None,
    }
}

/// Scans a brace-structured source file for declarations.
fn brace_symbols(
    masked_lines: &[&str],
    index: &BraceIndex<'_>,
    language: OutlineLanguage,
) -> Vec<RawSymbol> {
    let mut symbols: Vec<RawSymbol> = Vec::new();
    // Indices of symbols whose body still encloses the current line.
    let mut open: Vec<usize> = Vec::new();
    // Depth of an open Go `type (...)` group, if any.
    let mut go_type_group: Option<usize> = None;

    for (line_idx, masked_line) in masked_lines.iter().enumerate() {
        let depth = index.line_depths[line_idx];
        while let Some(&top) = open.last() {
            if symbols[top].end_line < line_idx + 1 {
                open.pop();
            } else {
                break;
            }
        }
        let trimmed = masked_line.trim_start();
        if trimmed.is_empty() {
            continue;
        }

        let mut in_go_type_group = false;
        if language == OutlineLanguage::Go {
            if trimmed.starts_with("type (") || trimmed == "type (" {
                go_type_group = Some(depth);
                continue;
            }
            if let Some(group_depth) = go_type_group {
                if depth == group_depth && trimmed.starts_with(')') {
                    go_type_group = None;
                    continue;
                }
                in_go_type_group = depth == group_depth;
            }
        }

        // Innermost open container when this line sits directly in its body.
        let member_container: Option<(String, &'static str)> = open.last().and_then(|&entry| {
            let symbol = &symbols[entry];
            (symbol.body_depth == Some(depth) && is_type_container_kind(symbol.kind))
                .then(|| (symbol.name.clone(), symbol.kind))
        });

        let declaration = if in_go_type_group {
            go_group_declaration(trimmed)
        } else {
            match language {
                OutlineLanguage::Rust => rust_declaration(trimmed),
                OutlineLanguage::TypeScript | OutlineLanguage::JavaScript => {
                    ts_declaration(trimmed, depth).or_else(|| {
                        let (container, _) = member_container.as_ref()?;
                        ts_member_declaration(trimmed).map(|(name, kind)| RawDecl {
                            name,
                            kind,
                            container: Some(container.clone()),
                        })
                    })
                }
                OutlineLanguage::Go => go_declaration(trimmed),
                OutlineLanguage::Swift => swift_declaration(trimmed),
                OutlineLanguage::Java => java_declaration(trimmed, member_container.as_ref()),
                OutlineLanguage::Kotlin => kotlin_declaration(trimmed),
                OutlineLanguage::Cpp => cpp_declaration(trimmed).or_else(|| {
                    let (container, _) = member_container.as_ref()?;
                    cpp_member_declaration(trimmed, container.clone())
                }),
                OutlineLanguage::CSharp => csharp_declaration(trimmed, member_container.as_ref()),
                OutlineLanguage::Python => None,
            }
        };

        let Some(declaration) = declaration else {
            continue;
        };
        if language == OutlineLanguage::Kotlin && declaration.kind == "property" {
            // Only file-level and member properties belong in an outline; a `val`/`var`
            // inside a function body is a local. Properties never become containers, and
            // their extent stays on the declaration line unless an initializer brace opens
            // there (`val x = run {`), so a constructor parameter does not swallow the
            // class body that follows it.
            if depth != 0 && member_container.is_none() {
                continue;
            }
            let extent = declaration_extent(index, masked_lines, line_idx, language);
            let end_line = if extent.body_depth.is_some() && trimmed.contains('{') {
                extent.end_line
            } else {
                line_idx
            };
            symbols.push(RawSymbol {
                name: declaration.name,
                kind: declaration.kind,
                line: line_idx + 1,
                end_line: end_line + 1,
                body_depth: None,
                container_hint: declaration.container,
            });
            continue;
        }
        let extent = declaration_extent(index, masked_lines, line_idx, language);
        if matches!(
            language,
            OutlineLanguage::Java | OutlineLanguage::Cpp | OutlineLanguage::CSharp
        ) && extent.body_depth.is_none()
            && matches!(declaration.kind, "method" | "function")
        {
            continue;
        }
        if language == OutlineLanguage::CSharp && declaration.kind == "namespace" {
            // A file-scoped namespace has no brace body; leave it unopened so the
            // types that follow stay at file scope.
            symbols.push(RawSymbol {
                name: declaration.name,
                kind: declaration.kind,
                line: line_idx + 1,
                end_line: extent.end_line + 1,
                body_depth: extent.body_depth,
                container_hint: declaration.container,
            });
            continue;
        }
        symbols.push(RawSymbol {
            name: declaration.name,
            kind: declaration.kind,
            line: line_idx + 1,
            end_line: extent.end_line + 1,
            body_depth: extent.body_depth,
            container_hint: declaration.container,
        });
        open.push(symbols.len() - 1);
    }
    symbols
}

/// Strips Rust visibility and declaration modifiers, keeping `const` when it declares an item.
fn strip_rust_modifiers(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_start();
        if let Some(rest) = strip_keyword(trimmed, "pub") {
            let rest = rest.trim_start();
            if let Some(paren_rest) = rest.strip_prefix('(') {
                if let Some(close) = paren_rest.find(')') {
                    line = &paren_rest[close + 1..];
                    continue;
                }
            } else {
                line = rest;
                continue;
            }
        }
        if trimmed == "extern" || trimmed.starts_with("extern ") {
            line = trimmed["extern".len()..].trim_start();
            if line.starts_with('"')
                && let Some(close) = line[1..].find('"')
            {
                line = &line[close + 2..];
            }
            continue;
        }
        let mut matched = false;
        for modifier in ["async", "unsafe", "default", "auto"] {
            if let Some(rest) = strip_keyword(trimmed, modifier) {
                line = rest;
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        if let Some(rest) = strip_keyword(trimmed, "const") {
            let after = rest.trim_start();
            if after.starts_with("fn")
                || after.starts_with("async")
                || after.starts_with("unsafe")
                || after.starts_with("extern")
                || after.starts_with("impl")
            {
                line = rest;
                continue;
            }
        }
        return trimmed;
    }
}

/// Parses one Rust declaration line.
fn rust_declaration(line: &str) -> Option<RawDecl> {
    let line = strip_rust_modifiers(line);
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    if let Some(rest) = strip_keyword(line, "fn") {
        let (name, _) = take_ident(rest)?;
        return Some(RawDecl::new(name, "function"));
    }
    for (keyword, kind) in [
        ("struct", "struct"),
        ("enum", "enum"),
        ("union", "union"),
        ("trait", "trait"),
        ("mod", "module"),
        ("type", "type"),
        ("const", "const"),
    ] {
        if let Some(rest) = strip_keyword(line, keyword) {
            let (name, _) = take_ident(rest)?;
            return Some(RawDecl::new(name, kind));
        }
    }
    if let Some(rest) = strip_keyword(line, "static") {
        let rest = rest.trim_start();
        let rest = rest.strip_prefix("mut ").unwrap_or(rest);
        let (name, _) = take_ident(rest)?;
        return Some(RawDecl::new(name, "static"));
    }
    if let Some(rest) = line.strip_prefix("macro_rules!") {
        let (name, _) = take_ident(rest)?;
        return Some(RawDecl::new(name, "macro"));
    }
    if let Some(rest) = strip_keyword(line, "impl") {
        let target = impl_target(rest)?;
        return Some(RawDecl::new(&target, "impl"));
    }
    None
}

/// Returns the type an `impl` block is for (`impl Trait for Type` → `Type`).
fn impl_target(rest: &str) -> Option<String> {
    let mut rest = rest.trim_start();
    if rest.starts_with('<') {
        let mut depth = 0usize;
        for (index, ch) in rest.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        rest = &rest[index + 1..];
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    let rest = rest.trim();
    // ` for ` at angle-bracket depth 0 separates the trait from the implementing type.
    let mut angle = 0i32;
    let mut for_at = None;
    for (index, ch) in rest.char_indices() {
        match ch {
            '<' => angle += 1,
            '>' => angle -= 1,
            ' ' if angle == 0 && rest[index..].starts_with(" for ") => {
                for_at = Some(index);
                break;
            }
            _ => {}
        }
    }
    let target = match for_at {
        Some(index) => &rest[index + " for ".len()..],
        None => rest,
    };
    type_name(target)
}

/// Reduces a type fragment to its bare name (`&'a mut Foo<T>` → `Foo`).
fn type_name(fragment: &str) -> Option<String> {
    let mut fragment = fragment.trim();
    loop {
        if let Some(rest) = fragment.strip_prefix('&') {
            fragment = rest.trim_start();
            continue;
        }
        if let Some(rest) = fragment.strip_prefix('*') {
            fragment = rest.trim_start();
            continue;
        }
        if let Some(rest) = fragment.strip_prefix("mut ") {
            fragment = rest.trim_start();
            continue;
        }
        if fragment.starts_with('\'') {
            let position = fragment.find(char::is_whitespace)?;
            fragment = fragment[position..].trim_start();
            continue;
        }
        break;
    }
    let end = fragment
        .find(|ch: char| matches!(ch, '<' | '{' | '(' | '[') || ch.is_whitespace())
        .unwrap_or(fragment.len());
    let path = &fragment[..end];
    let last = path.rsplit("::").next()?.trim();
    if last.is_empty() {
        None
    } else {
        Some(last.to_string())
    }
}

/// Strips TypeScript/JavaScript modifiers before a declaration.
fn strip_ts_modifiers(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_start();
        let mut matched = false;
        for modifier in [
            "export",
            "default",
            "declare",
            "abstract",
            "async",
            "public",
            "private",
            "protected",
            "static",
            "readonly",
            "override",
        ] {
            if let Some(rest) = strip_keyword(trimmed, modifier) {
                line = rest;
                matched = true;
                break;
            }
        }
        if !matched {
            return trimmed;
        }
    }
}

/// Parses one TypeScript/JavaScript declaration line.
fn ts_declaration(line: &str, depth: usize) -> Option<RawDecl> {
    let line = strip_ts_modifiers(line);
    if line.is_empty() {
        return None;
    }
    if let Some(rest) = strip_keyword(line, "function") {
        let rest = rest.trim_start().trim_start_matches('*').trim_start();
        let (name, _) = take_ident(rest)?;
        return Some(RawDecl::new(name, "function"));
    }
    // `const enum Foo` is still an enum.
    let line = match strip_keyword(line, "const")
        .map(str::trim_start)
        .and_then(|rest| strip_keyword(rest, "enum").map(|_| rest))
    {
        Some(rest) => rest,
        None => line,
    };
    for (keyword, kind) in [
        ("class", "class"),
        ("interface", "interface"),
        ("enum", "enum"),
        ("namespace", "namespace"),
        ("module", "module"),
    ] {
        if let Some(rest) = strip_keyword(line, keyword) {
            let (name, _) = take_ident(rest)?;
            return Some(RawDecl::new(name, kind));
        }
    }
    if let Some(rest) = strip_keyword(line, "type") {
        let (name, after) = take_ident(rest)?;
        if after.trim_start().starts_with(['=', '<']) {
            return Some(RawDecl::new(name, "type"));
        }
    }
    if let Some(rest) = strip_keyword(line, "const")
        .or_else(|| strip_keyword(line, "let"))
        .or_else(|| strip_keyword(line, "var"))
    {
        let (name, after) = take_ident(rest)?;
        if let Some(rhs) = after.trim_start().strip_prefix('=') {
            let rhs = rhs.trim_start();
            if rhs.contains("=>") || rhs.starts_with("function") {
                return Some(RawDecl::new(name, "function"));
            }
            if depth == 0 {
                let upper = name
                    .chars()
                    .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_');
                return Some(RawDecl::new(name, if upper { "const" } else { "variable" }));
            }
        }
    }
    None
}

/// Parses one TypeScript/JavaScript class, interface or namespace member.
fn ts_member_declaration(line: &str) -> Option<(String, &'static str)> {
    let line = strip_ts_modifiers(line);
    let line = strip_keyword(line, "get")
        .or_else(|| strip_keyword(line, "set"))
        .map(str::trim_start)
        .unwrap_or(line);
    let line = line.trim_start_matches('*').trim_start();
    // `#private` members are identifiers too.
    let (name, rest) = if let Some(private_rest) = line.strip_prefix('#') {
        let (name, rest) = take_ident(private_rest)?;
        (format!("#{name}"), rest)
    } else {
        let (name, rest) = take_ident(line)?;
        (name.to_string(), rest)
    };
    let rest = rest.trim_start();
    let rest = if rest.starts_with('<') {
        let close = rest.find('>')?;
        rest[close + 1..].trim_start()
    } else {
        rest
    };
    if rest.starts_with('(') {
        return Some((name, "method"));
    }
    if let Some(rhs) = rest.strip_prefix('=') {
        let rhs = rhs.trim_start();
        let kind = if rhs.contains("=>") || rhs.starts_with("function") {
            "method"
        } else {
            "property"
        };
        return Some((name, kind));
    }
    if rest.starts_with(':') || rest.starts_with('?') {
        return Some((name, "property"));
    }
    None
}

/// Strips Swift modifiers and attributes before a declaration.
fn strip_swift_modifiers(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix('@') {
            let end = rest
                .find(|ch: char| ch.is_whitespace() || ch == '(')
                .unwrap_or(rest.len());
            let mut rest = &rest[end..];
            if rest.starts_with('(')
                && let Some(close) = rest.find(')')
            {
                rest = &rest[close + 1..];
            }
            line = rest;
            continue;
        }
        let mut matched = false;
        for modifier in [
            "public",
            "private",
            "fileprivate",
            "internal",
            "open",
            "final",
            "static",
            "override",
            "mutating",
            "nonmutating",
            "convenience",
            "required",
            "lazy",
            "weak",
            "unowned",
            "dynamic",
            "indirect",
            "async",
        ] {
            if let Some(rest) = strip_keyword(trimmed, modifier) {
                line = rest;
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        // `class func` / `class var`: `class` is a modifier, not a type declaration.
        if let Some(rest) = strip_keyword(trimmed, "class") {
            let after = rest.trim_start();
            if ["func", "var", "let", "init", "subscript"]
                .iter()
                .any(|keyword| after.starts_with(keyword))
            {
                line = rest;
                continue;
            }
        }
        return trimmed;
    }
}

/// Parses one Swift declaration line.
fn swift_declaration(line: &str) -> Option<RawDecl> {
    let line = strip_swift_modifiers(line);
    if line.is_empty() {
        return None;
    }
    if let Some(rest) = strip_keyword(line, "func") {
        let (name, _) = take_ident(rest)?;
        return Some(RawDecl::new(name, "function"));
    }
    if line.starts_with("init")
        && !line[4..].starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Some(RawDecl::new("init", "initializer"));
    }
    if line.starts_with("deinit") {
        return Some(RawDecl::new("deinit", "initializer"));
    }
    if let Some(rest) = strip_keyword(line, "subscript") {
        let _ = rest;
        return Some(RawDecl::new("subscript", "function"));
    }
    for (keyword, kind) in [
        ("class", "class"),
        ("struct", "struct"),
        ("enum", "enum"),
        ("protocol", "protocol"),
        ("extension", "extension"),
        ("actor", "class"),
        ("typealias", "type"),
    ] {
        if let Some(rest) = strip_keyword(line, keyword) {
            let (name, _) = take_ident(rest)?;
            return Some(RawDecl::new(name, kind));
        }
    }
    for (keyword, kind) in [("var", "property"), ("let", "const")] {
        if let Some(rest) = strip_keyword(line, keyword) {
            let (name, _) = take_ident(rest)?;
            return Some(RawDecl::new(name, kind));
        }
    }
    None
}

/// Parses one Go declaration line.
fn go_declaration(line: &str) -> Option<RawDecl> {
    if let Some(rest) = strip_keyword(line, "func") {
        let rest = rest.trim_start();
        if rest.starts_with('(') {
            let close = rest.find(')')?;
            let receiver = &rest[1..close];
            let receiver_type = receiver.split_whitespace().last().unwrap_or(receiver);
            let container = type_name(receiver_type);
            let (name, _) = take_ident(&rest[close + 1..])?;
            return Some(RawDecl {
                name: name.to_string(),
                kind: "method",
                container,
            });
        }
        let (name, _) = take_ident(rest)?;
        return Some(RawDecl::new(name, "function"));
    }
    if let Some(rest) = strip_keyword(line, "type") {
        let rest = rest.trim_start();
        if rest.starts_with('(') {
            return None;
        }
        return type_declaration(rest);
    }
    None
}

/// Parses one entry of a grouped Go `type (...)` block.
fn go_group_declaration(line: &str) -> Option<RawDecl> {
    type_declaration(line)
}

/// Parses `Name struct {...}`, `Name interface {...}` or `Name underlying`.
fn type_declaration(line: &str) -> Option<RawDecl> {
    let (name, after) = take_ident(line)?;
    let after = after.trim_start();
    let kind = if after.starts_with("struct") {
        "struct"
    } else if after.starts_with("interface") {
        "interface"
    } else {
        "type"
    };
    Some(RawDecl::new(name, kind))
}

/// Parses Python `class`/`def` declarations from indentation.
fn python_symbols(masked_lines: &[&str]) -> Vec<RawSymbol> {
    let mut symbols = Vec::new();
    for (line_idx, masked_line) in masked_lines.iter().enumerate() {
        let trimmed = masked_line.trim_start();
        let (rest, kind) = if let Some(rest) = trimmed.strip_prefix("async def ") {
            (rest, "function")
        } else if let Some(rest) = trimmed.strip_prefix("def ") {
            (rest, "function")
        } else if let Some(rest) = trimmed.strip_prefix("class ") {
            (rest, "class")
        } else {
            continue;
        };
        let Some((name, _)) = take_ident(rest) else {
            continue;
        };
        let indent = indent_width(masked_line);
        let end_line = python_block_end(masked_lines, line_idx, indent);
        symbols.push(RawSymbol {
            name: name.to_string(),
            kind,
            line: line_idx + 1,
            end_line: end_line + 1,
            body_depth: None,
            container_hint: None,
        });
    }
    symbols
}

/// Returns the last line (0-based) of the indented block starting at `start`.
fn python_block_end(masked_lines: &[&str], start: usize, indent: usize) -> usize {
    let mut end = start;
    for (line_idx, line) in masked_lines.iter().enumerate().skip(start + 1) {
        if line.trim().is_empty() {
            continue;
        }
        if indent_width(line) <= indent {
            break;
        }
        end = line_idx;
    }
    end
}

/// Returns whether `ch` may follow a keyword in declarations such as `fun<T> foo()`.
fn keyword_boundary(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '<' | '(' | '!' | ':' | '{' | '[' | '=' | '>')
}

/// Strips `keyword` from the start of `line` when it is a whole word.
fn strip_any_keyword<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(keyword)?;
    match rest.chars().next() {
        None => Some(rest),
        Some(ch) if keyword_boundary(ch) => Some(rest),
        _ => None,
    }
}

/// Drops a leading dotted name and any whitespace after it.
fn strip_dotted_prefix(line: &str) -> &str {
    let mut end = 0usize;
    for (index, ch) in line.char_indices() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            end = index + ch.len_utf8();
        } else {
            break;
        }
    }
    while end > 0 && line[..end].ends_with('.') {
        end -= 1;
    }
    line[end..].trim_start()
}

/// Reads a leading dotted name (such as a C# namespace) as written.
fn take_dotted_name(input: &str) -> Option<String> {
    let input = input.trim_start();
    let mut end = 0usize;
    for (index, ch) in input.char_indices() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            end = index + ch.len_utf8();
        } else {
            break;
        }
    }
    while end > 0 && input[..end].ends_with('.') {
        end -= 1;
    }
    if end == 0 {
        None
    } else {
        Some(input[..end].to_string())
    }
}

/// Finds the byte index of the first opening parenthesis at angle-bracket depth zero.
fn find_top_level_paren(text: &str) -> Option<usize> {
    let mut angle = 0i32;
    for (index, ch) in text.char_indices() {
        match ch {
            '<' => angle += 1,
            '>' => angle = (angle - 1).max(0),
            '(' if angle == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

/// Skips a balanced angle-bracket group at the start of `text`, if any.
fn skip_angle_brackets(text: &str) -> &str {
    let text = text.trim_start();
    if !text.starts_with('<') {
        return text;
    }
    let mut depth = 0i32;
    for (index, ch) in text.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return text[index + 1..].trim_start();
                }
            }
            _ => {}
        }
    }
    text
}

/// Strips leading annotations and modifiers shared by the newer brace languages.
fn strip_annotations_and_modifiers<'a>(
    mut line: &'a str,
    modifiers: &[&str],
    annotations: bool,
) -> &'a str {
    loop {
        let trimmed = line.trim_start();
        if annotations && trimmed.starts_with('@') {
            let rest = strip_dotted_prefix(&trimmed[1..]);
            if let Some(paren) = rest.strip_prefix('(') {
                let mut depth = 1i32;
                let mut consumed = 0usize;
                for (index, ch) in paren.char_indices() {
                    match ch {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                consumed = index + ch.len_utf8();
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                line = if consumed > 0 {
                    &paren[consumed..]
                } else {
                    rest
                };
            } else {
                line = rest;
            }
            continue;
        }
        let mut matched = false;
        for modifier in modifiers {
            if let Some(rest) = strip_any_keyword(trimmed, modifier) {
                line = rest;
                matched = true;
                break;
            }
        }
        if !matched {
            return trimmed;
        }
    }
}

/// Whether `prefix` contains any of `words` as a whitespace-separated token.
fn prefix_has_word(prefix: &str, words: &[&str]) -> bool {
    prefix
        .split_whitespace()
        .any(|token| words.contains(&token))
}

/// Reduces the last token of `prefix` to a plain identifier.
fn last_token_name(prefix: &str) -> Option<String> {
    let token = prefix.split_whitespace().last()?;
    let token = token.rsplit('.').next().unwrap_or(token);
    let token = token.split('<').next().unwrap_or(token);
    let (name, rest) = take_ident(token)?;
    if rest.is_empty() {
        Some(name.to_string())
    } else {
        None
    }
}

const JAVA_MODIFIERS: &[&str] = &[
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "synchronized",
    "native",
    "strictfp",
    "transient",
    "volatile",
    "default",
];

/// Parses one Java declaration line.
fn java_declaration(
    line: &str,
    member_container: Option<&(String, &'static str)>,
) -> Option<RawDecl> {
    let trimmed = line.trim_start();
    // `@interface` must be checked before the annotation stripper eats the `@`.
    let mut ann_probe = trimmed;
    loop {
        let probe = ann_probe.trim_start();
        if probe.starts_with('@') {
            if let Some(rest) = probe.strip_prefix("@interface") {
                let boundary = match rest.chars().next() {
                    None => true,
                    Some(ch) => ch.is_whitespace() || ch == '<',
                };
                if boundary {
                    let (name, _) = take_ident(rest)?;
                    return Some(RawDecl::new(name, "annotation"));
                }
            }
            break;
        }
        let mut next = probe;
        let mut progressed = false;
        for modifier in JAVA_MODIFIERS {
            if let Some(rest) = strip_any_keyword(probe, modifier) {
                next = rest;
                progressed = true;
                break;
            }
        }
        if !progressed {
            break;
        }
        ann_probe = next;
    }
    let stripped = strip_annotations_and_modifiers(line, JAVA_MODIFIERS, true);
    if stripped.is_empty() {
        return None;
    }
    for (keyword, kind) in [
        ("class", "class"),
        ("interface", "interface"),
        ("enum", "enum"),
        ("record", "record"),
    ] {
        if let Some(rest) = strip_keyword(stripped, keyword) {
            let (name, _) = take_ident(rest)?;
            return Some(RawDecl::new(name, kind));
        }
    }
    let (container, _) = member_container?;
    let name = java_member_name(stripped, container)?;
    Some(RawDecl {
        name,
        kind: "method",
        container: Some(container.clone()),
    })
}

/// Parses a Java method or constructor signature inside a type body.
fn java_member_name(line: &str, container: &str) -> Option<String> {
    let paren = find_top_level_paren(line)?;
    let prefix = &line[..paren];
    if prefix.contains(['=', ';', '{'])
        || prefix_has_word(prefix, &["return", "new", "throw", "case"])
    {
        return None;
    }
    let tokens: Vec<&str> = prefix.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    if matches!(
        tokens[0],
        "if" | "for"
            | "while"
            | "switch"
            | "catch"
            | "synchronized"
            | "return"
            | "throw"
            | "case"
            | "else"
            | "do"
            | "try"
    ) {
        return None;
    }
    let name = last_token_name(prefix)?;
    // A lone prefix token is only a constructor when it names the enclosing type;
    // anything else (an enum constant call, a bare invocation) is not a declaration.
    if tokens.len() == 1 && tokens[0] != container {
        return None;
    }
    Some(name)
}

const KOTLIN_MODIFIERS: &[&str] = &[
    "public",
    "private",
    "protected",
    "internal",
    "final",
    "open",
    "abstract",
    "override",
    "suspend",
    "inline",
    "noinline",
    "crossinline",
    "external",
    "actual",
    "expect",
    "sealed",
    "data",
    "value",
    "annotation",
    "inner",
    "lateinit",
    "const",
    "operator",
    "infix",
    "tailrec",
];

/// Parses one Kotlin declaration line.
fn kotlin_declaration(line: &str) -> Option<RawDecl> {
    let mut stripped = strip_annotations_and_modifiers(line, KOTLIN_MODIFIERS, true);
    let mut is_enum = false;
    // `enum`/`sealed` can be the declaration keyword itself (`enum class`, `sealed class`);
    // pull them back out here rather than treating them as generic modifiers.
    if let Some(rest) = strip_keyword(stripped, "enum") {
        is_enum = true;
        stripped = rest.trim_start();
    }
    if let Some(rest) = strip_keyword(stripped, "sealed") {
        stripped = rest.trim_start();
    }
    loop {
        let trimmed = stripped.trim_start();
        let mut matched = false;
        for kw in ["data", "value"] {
            if let Some(rest) = strip_keyword(trimmed, kw) {
                stripped = rest;
                matched = true;
                break;
            }
        }
        if !matched {
            if let Some(rest) = strip_keyword(trimmed, "enum") {
                is_enum = true;
                stripped = rest.trim_start();
                continue;
            }
            break;
        }
    }
    if stripped.is_empty() {
        return None;
    }
    let companion_probe = stripped.trim_start();
    if let Some(rest) = strip_keyword(companion_probe, "companion")
        && let Some(after_object) = strip_keyword(rest.trim_start(), "object")
    {
        let after_object = after_object.trim_start();
        let named = take_ident(after_object);
        let name = match named {
            Some((name, _)) if after_object.starts_with(name) && !after_object.starts_with('{') => {
                name.to_string()
            }
            _ => "companion".to_string(),
        };
        return Some(RawDecl::new(&name, "object"));
    }
    if let Some(rest) = strip_keyword(stripped, "fun") {
        let rest = rest.trim_start();
        if let Some(iface) = strip_keyword(rest, "interface") {
            let (name, _) = take_ident(iface)?;
            return Some(RawDecl::new(name, "interface"));
        }
        let rest = skip_angle_brackets(rest);
        let paren = find_top_level_paren(rest)?;
        let segment = rest[..paren].trim();
        let segment = segment.rsplit('.').next().unwrap_or(segment).trim();
        let (name, _) = take_ident(segment)?;
        // Property accessors are written `get() = ...` without `fun`, so a `fun get(...)`
        // or `fun set(...)` is an ordinary function.
        return Some(RawDecl::new(name, "function"));
    }
    for (keyword, kind) in [
        ("class", "class"),
        ("interface", "interface"),
        ("object", "object"),
        ("typealias", "type"),
    ] {
        if let Some(rest) = strip_keyword(stripped, keyword) {
            let rest = if kind == "class" {
                skip_angle_brackets(rest)
            } else {
                rest
            };
            let (name, _) = take_ident(rest)?;
            let resolved = if kind == "class" && is_enum {
                "enum"
            } else if kind == "object" {
                "object"
            } else {
                kind
            };
            return Some(RawDecl::new(name, resolved));
        }
    }
    for keyword in ["val", "var"] {
        if let Some(rest) = strip_keyword(stripped, keyword) {
            let (name, _) = take_ident(rest)?;
            return Some(RawDecl::new(name, "property"));
        }
    }
    None
}

const CSHARP_MODIFIERS: &[&str] = &[
    "public",
    "private",
    "protected",
    "internal",
    "static",
    "readonly",
    "abstract",
    "virtual",
    "override",
    "sealed",
    "async",
    "extern",
    "partial",
    "unsafe",
    "new",
    "volatile",
    "const",
    "required",
];

/// Parses one C# declaration line.
fn csharp_declaration(
    line: &str,
    member_container: Option<&(String, &'static str)>,
) -> Option<RawDecl> {
    let stripped = strip_annotations_and_modifiers(line, CSHARP_MODIFIERS, true);
    if stripped.is_empty() {
        return None;
    }
    if let Some(rest) = strip_keyword(stripped, "namespace") {
        let name = take_dotted_name(rest)?;
        return Some(RawDecl::new(&name, "namespace"));
    }
    for (keyword, kind) in [
        ("class", "class"),
        ("struct", "struct"),
        ("interface", "interface"),
        ("enum", "enum"),
    ] {
        if let Some(rest) = strip_keyword(stripped, keyword) {
            let (name, _) = take_ident(rest)?;
            return Some(RawDecl::new(name, kind));
        }
    }
    if let Some(rest) = strip_keyword(stripped, "record") {
        let rest = rest.trim_start();
        let rest = strip_keyword(rest, "class")
            .or_else(|| strip_keyword(rest, "struct"))
            .map(str::trim_start)
            .unwrap_or(rest);
        let (name, _) = take_ident(rest)?;
        return Some(RawDecl::new(name, "record"));
    }
    let (container, _) = member_container?;
    let name = csharp_member_name(stripped, container)?;
    Some(RawDecl {
        name,
        kind: "method",
        container: Some(container.clone()),
    })
}

/// Parses a C# method or constructor signature inside a type body.
fn csharp_member_name(line: &str, container: &str) -> Option<String> {
    if let Some(op_at) = line.find(" operator ") {
        let after = &line[op_at + " operator ".len()..];
        if let Some(paren) = find_top_level_paren(after) {
            let op = after[..paren].trim();
            if !op.is_empty() {
                return Some(format!("operator {op}"));
            }
        }
    }
    let paren = find_top_level_paren(line)?;
    let prefix = &line[..paren];
    if prefix.contains(['=', ';', '{'])
        || prefix_has_word(prefix, &["return", "new", "throw", "case"])
    {
        return None;
    }
    let tokens: Vec<&str> = prefix.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    if matches!(
        tokens[0],
        "if" | "for"
            | "foreach"
            | "while"
            | "switch"
            | "catch"
            | "using"
            | "lock"
            | "return"
            | "throw"
            | "case"
            | "else"
            | "fixed"
    ) {
        return None;
    }
    let name = last_token_name(prefix)?;
    if name == "this" {
        return None;
    }
    if tokens.len() == 1 && tokens[0] != container {
        return None;
    }
    Some(name)
}

/// C++ type words that can never be a plain function name.
const CPP_TYPE_WORDS: &[&str] = &[
    "void", "bool", "char", "short", "int", "long", "float", "double", "unsigned", "signed",
    "auto", "wchar_t", "char8_t", "char16_t", "char32_t",
];

/// Reduces a qualified C++ name fragment to its innermost identifier.
fn qualifier_container(qualified: &str) -> Option<String> {
    let token = qualified.rsplit(':').next().unwrap_or(qualified);
    let token = token.split_whitespace().last().unwrap_or(token);
    take_ident(token).map(|(name, _)| name.to_string())
}

/// Parses a C++ call-like signature into its function name and qualifier container.
fn cpp_parse_call(line: &str) -> Option<(String, Option<String>)> {
    let first = take_ident(line).map(|(name, _)| name).unwrap_or("");
    if matches!(
        first,
        "if" | "for"
            | "while"
            | "switch"
            | "catch"
            | "return"
            | "sizeof"
            | "new"
            | "delete"
            | "throw"
            | "case"
            | "else"
            | "do"
            | "try"
            | "typedef"
            | "using"
            | "static_assert"
            | "concept"
            | "requires"
    ) {
        return None;
    }
    let paren = find_top_level_paren(line)?;
    let prefix = &line[..paren];
    if prefix.contains(['=', ';', '{', '}']) {
        return None;
    }
    if let Some(op_at) = prefix.find("operator") {
        let before = &prefix[..op_at];
        let after = prefix[op_at + "operator".len()..].trim();
        let container = if before.contains("::") {
            qualifier_container(before.trim_end_matches(':'))
        } else {
            None
        };
        let name = if after.is_empty() {
            "operator".to_string()
        } else {
            format!("operator {after}")
        };
        return Some((name, container));
    }
    let token = prefix.split_whitespace().last()?;
    let (name_part, container) = match token.rsplit_once("::") {
        Some((qual, last)) => (last, qualifier_container(qual)),
        None => (token, None),
    };
    let name_part = name_part.split('<').next().unwrap_or(name_part);
    let name_part = name_part.trim_start_matches(['*', '&', '~']);
    let (name, rest) = take_ident(name_part)?;
    if !rest.is_empty()
        || CPP_TYPE_WORDS.contains(&name)
        || matches!(
            name,
            "class" | "struct" | "enum" | "union" | "namespace" | "template" | "this"
        )
    {
        return None;
    }
    Some((name.to_string(), container))
}

/// Parses one C/C++ declaration line (types, namespaces and function signatures).
fn cpp_declaration(line: &str) -> Option<RawDecl> {
    let mut stripped = line.trim_start();
    loop {
        if let Some(rest) = strip_any_keyword(stripped, "template") {
            stripped = skip_angle_brackets(rest);
            continue;
        }
        if let Some(rest) = strip_any_keyword(stripped, "export") {
            stripped = rest.trim_start();
            continue;
        }
        if let Some(rest) = strip_any_keyword(stripped, "typedef") {
            stripped = rest.trim_start();
            continue;
        }
        break;
    }
    if let Some(rest) = strip_any_keyword(stripped, "inline") {
        stripped = rest.trim_start();
    }
    if stripped.is_empty() {
        return None;
    }
    if let Some(rest) = strip_keyword(stripped, "namespace") {
        let rest = rest.trim_start();
        let mut end = 0usize;
        for (index, ch) in rest.char_indices() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == ':' {
                end = index + ch.len_utf8();
            } else {
                break;
            }
        }
        while end > 0 && rest[..end].ends_with(':') {
            end -= 1;
        }
        if end == 0 {
            return None;
        }
        return Some(RawDecl::new(&rest[..end], "namespace"));
    }
    for (keyword, kind) in [("class", "class"), ("struct", "struct"), ("union", "union")] {
        if let Some(rest) = strip_keyword(stripped, keyword) {
            let (name, after) = take_ident(rest)?;
            // `struct stat st = {0};` or `struct node *next(...)` use the type rather than
            // define it: a definition continues with a body, base list, `final`, or `;`.
            if cpp_type_is_used_not_defined(after) {
                break;
            }
            return Some(RawDecl::new(name, kind));
        }
    }
    if let Some(rest) = strip_keyword(stripped, "enum") {
        let rest = rest.trim_start();
        let rest = strip_keyword(rest, "class")
            .or_else(|| strip_keyword(rest, "struct"))
            .map(str::trim_start)
            .unwrap_or(rest);
        let (name, _) = take_ident(rest)?;
        return Some(RawDecl::new(name, "enum"));
    }
    let (name, container) = cpp_parse_call(stripped)?;
    let kind = if container.is_some() {
        "method"
    } else {
        "function"
    };
    Some(RawDecl {
        name,
        kind,
        container,
    })
}

/// True when the text after `struct|class|union <Name>` names a variable, a pointer or
/// reference, or an initializer instead of continuing a type definition.
fn cpp_type_is_used_not_defined(after: &str) -> bool {
    let after = after.trim_start();
    let after = strip_keyword(after, "final").map_or(after, str::trim_start);
    match after.chars().next() {
        None | Some('{' | ':' | ';' | '<') => false,
        Some(ch) => ch == '*' || ch == '&' || ch == '=' || ch == '_' || ch.is_alphanumeric(),
    }
}

/// Parses a C++ member function definition inside a type body.
fn cpp_member_declaration(line: &str, container: String) -> Option<RawDecl> {
    let mut stripped = line.trim_start();
    if let Some(rest) = strip_any_keyword(stripped, "template") {
        stripped = skip_angle_brackets(rest);
    }
    let (name, hint) = cpp_parse_call(stripped)?;
    if hint.is_some() {
        return Some(RawDecl {
            name,
            kind: "method",
            container: hint,
        });
    }
    let paren = find_top_level_paren(stripped)?;
    let prefix = &stripped[..paren];
    let tokens: Vec<&str> = prefix.split_whitespace().collect();
    if tokens.len() == 1 {
        let only = tokens[0].trim_start_matches('~');
        if only != container {
            return None;
        }
    }
    Some(RawDecl {
        name,
        kind: "method",
        container: Some(container),
    })
}

/// Assigns containers, normalizes method kinds and drops locals.
fn finalize_outline(mut raw: Vec<RawSymbol>) -> Vec<OutlineSymbol> {
    raw.sort_by(|a, b| {
        a.line
            .cmp(&b.line)
            .then(b.end_line.cmp(&a.end_line))
            .then(a.name.cmp(&b.name))
            .then(a.kind.cmp(b.kind))
    });
    raw.dedup_by(|a, b| {
        a.name == b.name && a.kind == b.kind && a.line == b.line && a.end_line == b.end_line
    });

    // Innermost enclosing declaration of each symbol, by line range nesting.
    let mut containers: Vec<Option<usize>> = vec![None; raw.len()];
    let mut stack: Vec<usize> = Vec::new();
    for index in 0..raw.len() {
        while let Some(&top) = stack.last() {
            if raw[top].end_line < raw[index].line {
                stack.pop();
            } else {
                break;
            }
        }
        containers[index] = stack.last().copied();
        stack.push(index);
    }

    let mut outline = Vec::with_capacity(raw.len());
    for (index, symbol) in raw.iter().enumerate() {
        let container_index = containers[index];
        let mut kind = symbol.kind;
        if kind == "function"
            && let Some(container) = container_index
            && is_type_container_kind(raw[container].kind)
        {
            kind = "method";
        }
        // Locals inside a function body are noise, not outline entries.
        if matches!(kind, "variable" | "property" | "const" | "function")
            && let Some(container) = container_index
            && matches!(raw[container].kind, "function" | "method" | "initializer")
        {
            continue;
        }
        let container = symbol
            .container_hint
            .clone()
            .or_else(|| container_index.map(|container| raw[container].name.clone()));
        outline.push(OutlineSymbol {
            name: symbol.name.clone(),
            kind: kind.to_string(),
            line: symbol.line,
            end_line: symbol.end_line.max(symbol.line),
            container,
        });
    }
    outline
}

/// Host-provided async callbacks backing the `tools.*` namespace inside QuickJS.
///
/// All calls are first validated against [`PolicyEngine`] by `workbee-codemode` before
/// delegating to this trait.
pub trait HostTools: Send + Sync + std::fmt::Debug {
    fn read_file(&self, req: ReadFileRequest) -> HostFuture<'_, Value>;
    /// Batch variant of [`HostTools::read_file`].
    ///
    /// Hosts that keep whole-file text resident override this to answer several ranges from one
    /// lookup per distinct file; the default issues one sequential [`HostTools::read_file`] per
    /// requested range.
    fn read_files(&self, req: ReadFilesRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let mut reads = Vec::with_capacity(req.requests.len());
            for request in req.requests {
                reads.push(self.read_file(request).await?);
            }
            let total = reads.len();
            Ok(serde_json::json!({ "reads": reads, "total": total }))
        })
    }
    fn search_text(&self, req: SearchTextRequest) -> HostFuture<'_, Value>;
    /// Symbol outline of one source file.
    fn get_outline(&self, _req: GetOutlineRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.getOutline".to_string(),
                message: "getOutline is not implemented by this host".to_string(),
            })
        })
    }
    /// Cross-file symbol definition search.
    fn find_symbols(&self, _req: FindSymbolsRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.findSymbols".to_string(),
                message: "findSymbols is not implemented by this host".to_string(),
            })
        })
    }
    fn list_files(&self, req: ListFilesRequest) -> HostFuture<'_, Value>;
    fn read_skill(&self, req: ReadSkillRequest) -> HostFuture<'_, Value>;
    fn read_spill(&self, req: ReadSpillRequest) -> HostFuture<'_, Value>;
    /// Read-only `git status` of the session workspace.
    fn git_status(&self) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.gitStatus".to_string(),
                message: "gitStatus is not implemented by this host".to_string(),
            })
        })
    }
    /// Read-only `git diff`, never writing to the repository.
    fn git_diff(&self, _req: GitDiffRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.gitDiff".to_string(),
                message: "gitDiff is not implemented by this host".to_string(),
            })
        })
    }
    /// Read-only `git log`, never writing to the repository.
    fn git_log(&self, _req: GitLogRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.gitLog".to_string(),
                message: "gitLog is not implemented by this host".to_string(),
            })
        })
    }
    /// Read-only `git show`, never writing to the repository.
    fn git_show(&self, _req: GitShowRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.gitShow".to_string(),
                message: "gitShow is not implemented by this host".to_string(),
            })
        })
    }
    /// Restore one scoped file from a commit without running a mutating git command.
    fn git_restore(&self, _req: GitRestoreRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.gitRestore".to_string(),
                message: "gitRestore is not implemented by this host".to_string(),
            })
        })
    }
    fn apply_patch(&self, req: ApplyPatchRequest) -> HostFuture<'_, Value>;
    fn edit_file(&self, req: EditFileRequest) -> HostFuture<'_, Value>;
    fn write_file(&self, _req: WriteFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.writeFile".to_string(),
                message: "writeFile is not implemented by this host".to_string(),
            })
        })
    }
    fn delete_file(&self, _req: DeleteFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.deleteFile".to_string(),
                message: "deleteFile is not implemented by this host".to_string(),
            })
        })
    }
    fn move_file(&self, _req: MoveFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.moveFile".to_string(),
                message: "moveFile is not implemented by this host".to_string(),
            })
        })
    }
    fn run_preset(&self, req: RunPresetRequest) -> HostFuture<'_, Value>;
    fn publish_pr(&self, req: PublishPrRequest) -> HostFuture<'_, Value>;
    fn diagnostics(&self, req: DiagnosticsRequest) -> HostFuture<'_, Value> {
        let _ = req;
        Box::pin(async {
            Err(CodeModeError::HostToolError {
                tool: "tools.diagnostics".to_string(),
                message: "diagnostics is not implemented by this host".to_string(),
            })
        })
    }
}

/// Enforces the Rust host-layer [`PolicyEngine`] check before dispatching a built-in tool call.
pub(crate) fn enforce_builtin_policy(
    policy: &PolicyEngine,
    tool_name: &str,
    args: &Value,
) -> Result<(), CodeModeError> {
    match tool_name {
        "readFile" => {
            let req: ReadFileRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy
                .check_read(Path::new(&req.path))
                .map_err(|err| CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                })?;
            Ok(())
        }
        "readFiles" => {
            let req: ReadFilesRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            if req.requests.is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: "requests must contain at least one read".to_string(),
                });
            }
            if req.requests.len() > crate::MAX_HOST_CALLS {
                return Err(CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!(
                        "requests must contain at most {} reads",
                        crate::MAX_HOST_CALLS
                    ),
                });
            }
            for range in &req.requests {
                policy.check_read(Path::new(&range.path)).map_err(|err| {
                    CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: err.to_string(),
                    }
                })?;
            }
            Ok(())
        }
        "searchText" => {
            let req: SearchTextRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            if let Some(path) = req.path.as_deref() {
                policy
                    .check_read(Path::new(path))
                    .map_err(|err| CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: err.to_string(),
                    })?;
            }
            Ok(())
        }
        "getOutline" => {
            let req: GetOutlineRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy
                .check_read(Path::new(&req.path))
                .map_err(|err| CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                })?;
            Ok(())
        }
        "findSymbols" => {
            let req: FindSymbolsRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            if req.query.trim().is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: "query must not be empty".to_string(),
                });
            }
            if let Some(path) = req.path.as_deref() {
                policy
                    .check_read(Path::new(path))
                    .map_err(|err| CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: err.to_string(),
                    })?;
            }
            Ok(())
        }
        "listFiles" => {
            let req: ListFilesRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            if let Some(path) = req.path.as_deref() {
                policy
                    .check_read(Path::new(path))
                    .map_err(|err| CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: err.to_string(),
                    })?;
            }
            Ok(())
        }
        "readSkill" => {
            let req: ReadSkillRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            let name = req.name.trim();
            if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
                return Err(CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: format!("invalid skill name '{}'", req.name),
                });
            }
            Ok(())
        }
        "readSpill" => {
            let req: ReadSpillRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            let id = req.id.trim();
            if id.is_empty()
                || id.contains('/')
                || id.contains('\\')
                || id.contains("..")
                || id.contains('\0')
            {
                return Err(CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: format!("invalid spill id '{}'", req.id),
                });
            }
            if let Some(tail_lines) = req.tail_lines {
                if req.start_line.is_some() || req.end_line.is_some() {
                    return Err(CodeModeError::HostToolError {
                        tool: format!("tools.{tool_name}"),
                        message: "tailLines cannot be combined with startLine or endLine; pass tailLines alone or use a line range".to_string(),
                    });
                }
                if req.query.is_some() {
                    return Err(CodeModeError::HostToolError {
                        tool: format!("tools.{tool_name}"),
                        message: "tailLines cannot be combined with query; pass one mode per call"
                            .to_string(),
                    });
                }
                if tail_lines == 0 {
                    return Err(CodeModeError::HostToolError {
                        tool: format!("tools.{tool_name}"),
                        message: "tailLines must be at least 1".to_string(),
                    });
                }
            }
            if let Some(query) = req.query.as_deref() {
                let trimmed = query.trim();
                if trimmed.is_empty() {
                    return Err(CodeModeError::HostToolError {
                        tool: format!("tools.{tool_name}"),
                        message: "query must not be empty".to_string(),
                    });
                }
                if trimmed.contains(char::from(0)) {
                    return Err(CodeModeError::HostToolError {
                        tool: format!("tools.{tool_name}"),
                        message: "query must not contain a NUL byte".to_string(),
                    });
                }
            }
            Ok(())
        }
        "gitStatus" => {
            if !args.is_null() && args.as_object().is_none_or(|object| !object.is_empty()) {
                return Err(CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: "gitStatus takes no arguments".to_string(),
                });
            }
            Ok(())
        }
        "gitDiff" => {
            let req: GitDiffRequest = serde_json::from_value(optional_object_args(args.clone()))
                .map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            if let Some(path) = req.path.as_deref() {
                policy
                    .check_read(Path::new(path))
                    .map_err(|err| CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: err.to_string(),
                    })?;
            }
            if let Some(base) = req.base.as_deref() {
                validate_git_revision(base).map_err(|message| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message,
                })?;
            }
            Ok(())
        }
        "gitLog" => {
            let req: GitLogRequest = serde_json::from_value(optional_object_args(args.clone()))
                .map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            if let Some(path) = req.path.as_deref() {
                policy
                    .check_read(Path::new(path))
                    .map_err(|err| CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: err.to_string(),
                    })?;
            }
            Ok(())
        }
        "gitShow" => {
            let req: GitShowRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            validate_git_commit_rev(&req.rev).map_err(|message| CodeModeError::HostToolError {
                tool: format!("tools.{tool_name}"),
                message,
            })?;
            if req.path.is_none() && (req.start_line.is_some() || req.end_line.is_some()) {
                return Err(CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: "startLine and endLine require path (commit mode has no line range)"
                        .to_string(),
                });
            }
            if let Some(path) = req.path.as_deref() {
                policy
                    .check_read(Path::new(path))
                    .map_err(|err| CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: err.to_string(),
                    })?;
            }
            Ok(())
        }
        "applyPatch" => {
            let req: ApplyPatchRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            if req.patch.trim().is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: "patch must not be empty".to_string(),
                });
            }
            let header_targets = patch_target_paths(&req.patch);
            let pin = req.path.trim();
            let mut targets: Vec<&str> = Vec::new();
            if pin.is_empty() {
                if header_targets.is_empty() {
                    return Err(CodeModeError::HostToolError {
                        tool: format!("tools.{tool_name}"),
                        message: "a patch without file headers needs a path argument".to_string(),
                    });
                }
                targets.extend(header_targets.iter().map(String::as_str));
            } else {
                // A path argument pins the call to one file: a patch whose headers name any other
                // target would write somewhere the caller never named.
                if let Some(foreign) = header_targets.iter().find(|target| target.as_str() != pin) {
                    return Err(CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: format!(
                            "patch targets '{foreign}' but path is '{pin}'; omit path for a multi-file patch"
                        ),
                    });
                }
                targets.push(pin);
            }
            for target in targets {
                policy.check_write(Path::new(target)).map_err(|err| {
                    CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: err.to_string(),
                    }
                })?;
            }
            Ok(())
        }
        "editFile" => {
            let req: EditFileRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            let legacy_args_used = !req.old_text.is_empty()
                || !req.new_text.is_empty()
                || req.replace_all
                || req.expected_line.is_some();
            if let Some(edits) = &req.edits {
                if legacy_args_used {
                    return Err(CodeModeError::HostToolError {
                        tool: format!("tools.{tool_name}"),
                        message: "pass either edits or oldText/newText, not both".to_string(),
                    });
                }
                if edits.is_empty() {
                    return Err(CodeModeError::HostToolError {
                        tool: format!("tools.{tool_name}"),
                        message: "edits must contain at least one replacement".to_string(),
                    });
                }
                for (index, edit) in edits.iter().enumerate() {
                    if edit.old_text.is_empty() {
                        return Err(CodeModeError::HostToolError {
                            tool: format!("tools.{tool_name}"),
                            message: format!(
                                "edit {} has an empty oldText; use oldText/newText to create a file",
                                index + 1
                            ),
                        });
                    }
                }
            }
            policy.check_write(Path::new(&req.path)).map_err(|err| {
                CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                }
            })?;
            Ok(())
        }
        "gitRestore" => {
            let req: GitRestoreRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            if policy.is_read_only() {
                return Err(CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: "gitRestore is only permitted to a read-write worker".to_string(),
                });
            }
            policy.check_write(Path::new(&req.path)).map_err(|err| {
                CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                }
            })?;
            if let Some(source) = req.source.as_deref() {
                let source = source.trim();
                validate_git_commit_rev(source).map_err(|message| {
                    CodeModeError::HostToolError {
                        tool: format!("tools.{tool_name}"),
                        message,
                    }
                })?;
            }
            Ok(())
        }
        "writeFile" => {
            let req: WriteFileRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy.check_write(Path::new(&req.path)).map_err(|err| {
                CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                }
            })?;
            Ok(())
        }
        "deleteFile" => {
            let req: DeleteFileRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy.check_write(Path::new(&req.path)).map_err(|err| {
                CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                }
            })?;
            Ok(())
        }
        "moveFile" => {
            let req: MoveFileRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy.check_write(Path::new(&req.from)).map_err(|err| {
                CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                }
            })?;
            policy
                .check_write(Path::new(&req.to))
                .map_err(|err| CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: err.to_string(),
                })?;
            Ok(())
        }
        "runPreset" => {
            let req: RunPresetRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            policy
                .check_run_preset(&req.preset)
                .map_err(|_| CodeModeError::PresetNotAllowed {
                    preset: req.preset.clone(),
                    profile: policy.profile().as_str().to_string(),
                    allowed: policy.preset_allowlist().describe(),
                })?;
            Ok(())
        }
        "publishPr" => {
            // Publishing is hard-locked off for a read-only worker: the switch never reaches the
            // session policy, so this is a second line of defence, not the primary one.
            if policy.is_read_only() {
                return Err(CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: "publishPr is not permitted to a read-only worker".to_string(),
                });
            }
            if !policy.allows_publish_pr() {
                // Recoverable by design: the orchestrator integrates the branch itself, so
                // the worker should finish its report instead of burning policy-denial steps.
                return Err(CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: "publishPr is not allowed in this session (allowPublishPr is false); \
                              the orchestrator will commit, push, and open the PR from the \
                              worktree and branch in the delivery report"
                        .to_string(),
                });
            }
            let req: PublishPrRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            if req.commit_message.trim().is_empty() || req.title.trim().is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: "commitMessage and title must not be empty".to_string(),
                });
            }
            Ok(())
        }
        "diagnostics" => {
            // Both modes may run diagnostics: the presets it runs are bounded by the same
            // [presets].allow list as tools.runPreset and stay inside the session sandbox.
            let req: DiagnosticsRequest = serde_json::from_value(args.clone()).map_err(|err| {
                CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                }
            })?;
            if let Some(path) = req.path.as_deref() {
                policy
                    .check_read(Path::new(path))
                    .map_err(|err| CodeModeError::PolicyDenied {
                        tool: format!("tools.{tool_name}"),
                        reason: err.to_string(),
                    })?;
            }
            if let Some(runner) = req.runner.as_deref()
                && !DIAGNOSTICS_RUNNERS.contains(&runner.trim())
            {
                return Err(CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!(
                        "unsupported diagnostics runner '{runner}'; supported: {}",
                        DIAGNOSTICS_RUNNERS.join(", ")
                    ),
                });
            }
            Ok(())
        }
        _ => Err(CodeModeError::PolicyDenied {
            tool: format!("tools.{tool_name}"),
            reason: "unknown built-in tool".to_string(),
        }),
    }
}

/// Dispatches a validated built-in tool call to [`HostTools`].
pub(crate) async fn dispatch_builtin_tool(
    host_tools: &dyn HostTools,
    tool_name: &str,
    args: Value,
) -> Result<Value, CodeModeError> {
    match tool_name {
        "readFile" => {
            let req: ReadFileRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.read_file(req).await
        }
        "readFiles" => {
            let req: ReadFilesRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.read_files(req).await
        }
        "searchText" => {
            let req: SearchTextRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.search_text(req).await
        }
        "getOutline" => {
            let req: GetOutlineRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.get_outline(req).await
        }
        "findSymbols" => {
            let req: FindSymbolsRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.find_symbols(req).await
        }
        "listFiles" => {
            let req: ListFilesRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.list_files(req).await
        }
        "readSkill" => {
            let req: ReadSkillRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.read_skill(req).await
        }
        "readSpill" => {
            let req: ReadSpillRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.read_spill(req).await
        }
        "gitStatus" => host_tools.git_status().await,
        "gitDiff" => {
            let req: GitDiffRequest =
                serde_json::from_value(optional_object_args(args)).map_err(|err| {
                    CodeModeError::HostToolError {
                        tool: format!("tools.{tool_name}"),
                        message: format!("invalid arguments: {err}"),
                    }
                })?;
            host_tools.git_diff(req).await
        }
        "gitLog" => {
            let req: GitLogRequest =
                serde_json::from_value(optional_object_args(args)).map_err(|err| {
                    CodeModeError::HostToolError {
                        tool: format!("tools.{tool_name}"),
                        message: format!("invalid arguments: {err}"),
                    }
                })?;
            host_tools.git_log(req).await
        }
        "gitShow" => {
            let req: GitShowRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.git_show(req).await
        }
        "applyPatch" => {
            let req: ApplyPatchRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.apply_patch(req).await
        }
        "editFile" => {
            let req: EditFileRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.edit_file(req).await
        }
        "gitRestore" => {
            let req: GitRestoreRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.git_restore(req).await
        }
        "writeFile" => {
            let req: WriteFileRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.write_file(req).await
        }
        "deleteFile" => {
            let req: DeleteFileRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.delete_file(req).await
        }
        "moveFile" => {
            let req: MoveFileRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.move_file(req).await
        }
        "runPreset" => {
            let req: RunPresetRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.run_preset(req).await
        }
        "publishPr" => {
            let req: PublishPrRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.publish_pr(req).await
        }
        "diagnostics" => {
            let req: DiagnosticsRequest =
                serde_json::from_value(args).map_err(|err| CodeModeError::HostToolError {
                    tool: format!("tools.{tool_name}"),
                    message: format!("invalid arguments: {err}"),
                })?;
            host_tools.diagnostics(req).await
        }
        _ => Err(CodeModeError::PolicyDenied {
            tool: format!("tools.{tool_name}"),
            reason: "unknown built-in tool".to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use workbee_core::{PolicyConfig, PolicyProfile, PresetsConfig};

    fn policy(root: &Path) -> PolicyEngine {
        PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: root.to_path_buf(),
            scope_paths: vec!["src/**".to_string()],
            session_temp_dir: None,
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: Default::default(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: true,
        })
        .expect("policy")
    }

    fn policy_with_profile(root: &Path, profile: PolicyProfile) -> PolicyEngine {
        std::fs::create_dir_all(root.join(".session-tmp")).expect("session temp dir");
        PolicyEngine::new(PolicyConfig {
            profile,
            worktree_root: root.to_path_buf(),
            scope_paths: vec!["src/**".to_string()],
            session_temp_dir: Some(root.join(".session-tmp")),
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: Default::default(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: true,
        })
        .expect("policy")
    }

    #[test]
    fn git_restore_enforces_editor_scope_sensitive_git_and_source_rules() {
        let dir = tempfile::tempdir().expect("dir");
        let editor = policy(dir.path());

        // In-scope restore, with and without an explicit source, is accepted.
        enforce_builtin_policy(&editor, "gitRestore", &json!({ "path": "src/a.rs" }))
            .expect("default HEAD source");
        enforce_builtin_policy(
            &editor,
            "gitRestore",
            &json!({ "path": "src/a.rs", "source": "HEAD~1" }),
        )
        .expect("historical source");

        // A read-only worker is rejected at the policy layer as well as pre-flight.
        for profile in [PolicyProfile::Scout, PolicyProfile::Verifier] {
            let other = policy_with_profile(dir.path(), profile);
            let err = enforce_builtin_policy(&other, "gitRestore", &json!({ "path": "src/a.rs" }))
                .expect_err("gitRestore must stay read-write only");
            assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");
            assert!(err.to_string().contains("read-write worker"), "{err}");
        }

        // Out-of-scope, sensitive and .git paths all fail check_write.
        for path in [
            "outside.rs",
            ".env",
            "src/../.env",
            ".git/config",
            "src/../../escape.rs",
        ] {
            let err = enforce_builtin_policy(&editor, "gitRestore", &json!({ "path": path }))
                .expect_err("path must be denied");
            assert!(
                matches!(err, CodeModeError::PolicyDenied { .. }),
                "{path}: {err:?}"
            );
        }

        // An object-spec source must never reach git: ':' is refused outright.
        for source in ["HEAD:src/a.rs", ":0:src/a.rs", "HEAD:.env"] {
            let err = enforce_builtin_policy(
                &editor,
                "gitRestore",
                &json!({ "path": "src/a.rs", "source": source }),
            )
            .expect_err("object-spec source must be rejected");
            assert!(err.to_string().contains("must not contain ':'"), "{err}");
        }

        // Unknown fields are rejected instead of silently ignored.
        let err = enforce_builtin_policy(
            &editor,
            "gitRestore",
            &json!({ "path": "src/a.rs", "depth": 3 }),
        )
        .expect_err("unknown field");
        assert!(err.to_string().contains("invalid arguments"), "{err}");
    }

    #[test]
    fn diagnostics_policy_gates_profile_path_and_runner() {
        let dir = tempfile::tempdir().expect("dir");
        let editor = policy(dir.path());
        // Supported runner + readable path passes;
        // an unknown runner is rejected before any host dispatch.
        enforce_builtin_policy(
            &editor,
            "diagnostics",
            &json!({ "runner": "cargo", "path": "src/lib.rs" }),
        )
        .expect("supported runner with in-scope path");
        let err = enforce_builtin_policy(&editor, "diagnostics", &json!({ "runner": "prettier" }))
            .expect_err("unsupported runner must fail");
        assert!(err.to_string().contains("eslint"), "{err}");
        // A sensitive path is rejected through check_read.
        let err = enforce_builtin_policy(&editor, "diagnostics", &json!({ "path": ".env" }))
            .expect_err("sensitive path must fail");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");

        // A read-only worker may run diagnostics too: the presets it runs are bounded by the
        // same unified allowlist and stay inside the read-only sandbox.
        let scout = PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Scout,
            worktree_root: dir.path().to_path_buf(),
            scope_paths: vec!["**".to_string()],
            session_temp_dir: None,
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: Default::default(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        })
        .expect("read-only policy");
        enforce_builtin_policy(&scout, "diagnostics", &json!({ "path": "src/lib.rs" }))
            .expect("a read-only worker may run diagnostics");
        let err = enforce_builtin_policy(&scout, "diagnostics", &json!({ "path": ".env" }))
            .expect_err("sensitive path must fail for a read-only worker too");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");
    }
    #[test]
    fn read_files_checks_every_requested_path() {
        let dir = tempfile::tempdir().expect("dir");
        let policy = policy(dir.path());

        enforce_builtin_policy(
            &policy,
            "readFiles",
            &json!({ "requests": [{ "path": "src/a.rs" }, { "path": "src/b.rs", "startLine": 2 }] }),
        )
        .expect("in-scope batch");

        let err = enforce_builtin_policy(
            &policy,
            "readFiles",
            &json!({ "requests": [{ "path": "src/a.rs" }, { "path": ".env" }] }),
        )
        .expect_err("one sensitive path fails the whole batch");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");

        let err = enforce_builtin_policy(&policy, "readFiles", &json!({ "requests": [] }))
            .expect_err("an empty batch is a no-op mistake");
        assert!(err.to_string().contains("at least one"), "{err}");
    }

    #[test]
    fn apply_patch_checks_every_file_target_before_dispatch() {
        let dir = tempfile::tempdir().expect("dir");
        let policy = policy(dir.path());

        // The second file is out of scope: the patch is denied even though the first is fine.
        let patch = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-a\n+b\n--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1 +1 @@\n-a\n+b\n";
        let err = enforce_builtin_policy(&policy, "applyPatch", &json!({ "patch": patch }))
            .expect_err("out-of-scope target");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");

        // A sensitive target is denied the same way.
        let err = enforce_builtin_policy(
            &policy,
            "applyPatch",
            &json!({ "patch": "--- a/.env\n+++ b/.env\n@@ -1 +1 @@\n-a\n+b\n" }),
        )
        .expect_err("sensitive target");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");

        // A pinned path that disagrees with the patch headers is denied.
        let err = enforce_builtin_policy(
            &policy,
            "applyPatch",
            &json!({ "path": "src/a.rs", "patch": "--- a/src/b.rs\n+++ b/src/b.rs\n@@ -1 +1 @@\n-a\n+b\n" }),
        )
        .expect_err("header mismatch");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");

        // A headerless patch needs a path to name its target.
        let err = enforce_builtin_policy(&policy, "applyPatch", &json!({ "patch": "+line" }))
            .expect_err("no target");
        assert!(err.to_string().contains("needs a path"), "{err}");

        enforce_builtin_policy(
            &policy,
            "applyPatch",
            &json!({ "path": "src/a.rs", "patch": "+line" }),
        )
        .expect("pinned headerless patch");
        enforce_builtin_policy(
            &policy,
            "applyPatch",
            &json!({ "patch": "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-a\n+b\n" }),
        )
        .expect("single header target");
    }

    #[test]
    fn edit_file_rejects_mixed_legacy_and_batch_arguments() {
        let dir = tempfile::tempdir().expect("dir");
        let policy = policy(dir.path());

        let err = enforce_builtin_policy(
            &policy,
            "editFile",
            &json!({
                "path": "src/a.rs",
                "oldText": "a",
                "newText": "b",
                "edits": [{ "oldText": "c", "newText": "d" }],
            }),
        )
        .expect_err("mixed args");
        assert!(err.to_string().contains("not both"), "{err}");

        let err = enforce_builtin_policy(
            &policy,
            "editFile",
            &json!({ "path": "src/a.rs", "edits": [] }),
        )
        .expect_err("empty edits");
        assert!(err.to_string().contains("at least one"), "{err}");

        enforce_builtin_policy(
            &policy,
            "editFile",
            &json!({ "path": "src/a.rs", "edits": [{ "oldText": "a", "newText": "b", "expectedLine": 3 }] }),
        )
        .expect("batch edit");
    }

    #[test]
    fn git_tools_check_optional_paths_and_revision_shape() {
        let dir = tempfile::tempdir().expect("dir");
        let policy = policy(dir.path());

        // No-argument calls (or an explicit empty object) are fine.
        enforce_builtin_policy(&policy, "gitStatus", &json!(null)).expect("status without args");
        enforce_builtin_policy(&policy, "gitStatus", &json!({})).expect("status with empty object");
        enforce_builtin_policy(&policy, "gitDiff", &json!(null)).expect("diff without args");
        enforce_builtin_policy(&policy, "gitLog", &json!({ "limit": 5 })).expect("log limit");

        // readSpill modes: a line range, a tail count, and a search query are each fine
        // alone, but tailLines cannot mix with a line range or a query, must be >= 1,
        // and a blank query is rejected.
        enforce_builtin_policy(
            &policy,
            "readSpill",
            &json!({ "id": "0001-exec.txt", "startLine": 1, "endLine": 5 }),
        )
        .expect("line-range read");
        enforce_builtin_policy(
            &policy,
            "readSpill",
            &json!({ "id": "0001-exec.txt", "tailLines": 5 }),
        )
        .expect("tail read");
        enforce_builtin_policy(
            &policy,
            "readSpill",
            &json!({ "id": "0001-exec.txt", "query": "error" }),
        )
        .expect("search read");
        let err = enforce_builtin_policy(
            &policy,
            "readSpill",
            &json!({ "id": "0001-exec.txt", "tailLines": 5, "startLine": 1 }),
        )
        .expect_err("tail plus range must fail");
        assert!(err.to_string().contains("tailLines"), "{err}");
        let err = enforce_builtin_policy(
            &policy,
            "readSpill",
            &json!({ "id": "0001-exec.txt", "tailLines": 5, "query": "error" }),
        )
        .expect_err("tail plus query must fail");
        assert!(err.to_string().contains("tailLines"), "{err}");
        let err = enforce_builtin_policy(
            &policy,
            "readSpill",
            &json!({ "id": "0001-exec.txt", "tailLines": 0 }),
        )
        .expect_err("zero tail must fail");
        assert!(err.to_string().contains("tailLines"), "{err}");
        let err = enforce_builtin_policy(
            &policy,
            "readSpill",
            &json!({ "id": "0001-exec.txt", "query": "   " }),
        )
        .expect_err("blank query must fail");
        assert!(err.to_string().contains("query"), "{err}");

        // A path argument goes through the sensitive/containment check.
        let err = enforce_builtin_policy(&policy, "gitDiff", &json!({ "path": ".env" }))
            .expect_err("sensitive path");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");
        let err = enforce_builtin_policy(&policy, "gitLog", &json!({ "path": "../escape" }))
            .expect_err("escaping path");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");
        enforce_builtin_policy(&policy, "gitDiff", &json!({ "path": "src/a.rs" }))
            .expect("in-scope path");

        // `base` must never be parseable as a git option.
        let err = enforce_builtin_policy(
            &policy,
            "gitDiff",
            &json!({ "base": "--output=/tmp/pwned" }),
        )
        .expect_err("option injection");
        assert!(err.to_string().contains("must not start with '-'"), "{err}");
        let err = enforce_builtin_policy(&policy, "gitDiff", &json!({ "base": "HEAD -- x" }))
            .expect_err("whitespace");
        assert!(err.to_string().contains("whitespace"), "{err}");
        enforce_builtin_policy(&policy, "gitDiff", &json!({ "base": "origin/main...HEAD" }))
            .expect("revision range");

        // Unknown fields are rejected instead of silently ignored.
        let err = enforce_builtin_policy(&policy, "gitLog", &json!({ "depth": 3 }))
            .expect_err("unknown field");
        assert!(err.to_string().contains("invalid arguments"), "{err}");

        // gitStatus takes no arguments at all.
        let err = enforce_builtin_policy(&policy, "gitStatus", &json!({ "path": "src/a.rs" }))
            .expect_err("status args");
        assert!(err.to_string().contains("takes no arguments"), "{err}");
    }

    #[test]
    fn git_show_rejects_object_specs_and_commit_mode_line_ranges() {
        let dir = tempfile::tempdir().expect("dir");
        let policy = policy(dir.path());

        // Commit mode and file mode both accept an ordinary revision.
        enforce_builtin_policy(&policy, "gitShow", &json!({ "rev": "HEAD" })).expect("commit mode");
        enforce_builtin_policy(
            &policy,
            "gitShow",
            &json!({ "rev": "HEAD~1", "path": "src/a.rs", "startLine": 2, "endLine": 4 }),
        )
        .expect("file mode with a line range");

        // A colon turns the revision into an object spec (`rev:path` or an index entry), which
        // would bypass the path policy entirely.
        for rev in ["HEAD:.env", ":0:.env", "HEAD:src/a.rs"] {
            let err = enforce_builtin_policy(&policy, "gitShow", &json!({ "rev": rev }))
                .expect_err("object spec must be rejected");
            assert!(err.to_string().contains("must not contain ':'"), "{err}");
        }
        // Option injection, whitespace and control characters stay rejected too.
        for rev in ["-n1", "--output=/tmp/pwned", "HEAD -- x", "HEAD\u{7f}"] {
            let err = enforce_builtin_policy(&policy, "gitShow", &json!({ "rev": rev }))
                .expect_err("malformed revision must be rejected");
            assert!(!err.to_string().is_empty(), "{err}");
        }
        assert!(validate_git_commit_rev("HEAD~2").is_ok());
        assert!(validate_git_commit_rev("HEAD:src/a.rs").is_err());

        // A line range only makes sense against one historical file.
        let err = enforce_builtin_policy(
            &policy,
            "gitShow",
            &json!({ "rev": "HEAD", "startLine": 1 }),
        )
        .expect_err("commit mode line range");
        assert!(err.to_string().contains("require path"), "{err}");

        // The historical path goes through the same sensitive/containment check as live reads.
        let err = enforce_builtin_policy(
            &policy,
            "gitShow",
            &json!({ "rev": "HEAD", "path": ".env" }),
        )
        .expect_err("sensitive historical path");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");
        let err = enforce_builtin_policy(
            &policy,
            "gitShow",
            &json!({ "rev": "HEAD", "path": "../escape" }),
        )
        .expect_err("escaping historical path");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");

        // Unknown fields are rejected instead of silently ignored.
        let err = enforce_builtin_policy(&policy, "gitShow", &json!({ "rev": "HEAD", "depth": 3 }))
            .expect_err("unknown field");
        assert!(err.to_string().contains("invalid arguments"), "{err}");
    }

    fn outline_lines(text: &str, language: OutlineLanguage) -> Vec<String> {
        parse_outline(text, language)
            .into_iter()
            .map(|symbol| match symbol.container {
                Some(container) => format!(
                    "{} {} {}-{} in {}",
                    symbol.kind, symbol.name, symbol.line, symbol.end_line, container
                ),
                None => format!(
                    "{} {} {}-{}",
                    symbol.kind, symbol.name, symbol.line, symbol.end_line
                ),
            })
            .collect()
    }

    #[test]
    fn rust_outline_reports_items_methods_and_line_ranges() {
        let source = r##"use std::fmt;

/// Doc with a fake fn in it.
pub struct Widget<T> {
    value: T,
}

impl<T: Clone> Widget<T> {
    pub fn new(value: T) -> Self {
        Self { value }
    }

    fn render(&self) -> String {
        let s = "brace { } and fn not_a_real_fn()";
        let raw = r#"raw } { "quoted" fn fake()"#;
        s.to_string()
    }
}

pub trait Draw {
    fn draw(&self);
}

mod inner {
    pub(crate) async fn helper() {}
}

macro_rules! shout {
    () => {};
}
"##;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Rust),
            vec![
                "struct Widget 4-6",
                "impl Widget 8-18",
                "method new 9-11 in Widget",
                "method render 13-17 in Widget",
                "trait Draw 20-22",
                "method draw 21-21 in Draw",
                "module inner 24-26",
                "function helper 25-25 in inner",
                "macro shout 28-30",
            ]
        );
    }

    #[test]
    fn typescript_outline_reports_types_members_and_arrow_functions() {
        let source = r#"export interface User {
    id: number;
    name(): string;
}

export type Id = string | number;

export const enum Color {
    Red,
    Green,
}

export class Repo<User> {
    private items: User[] = [];

    constructor(items: User[]) {
        this.items = items;
    }

    async find(id: number): Promise<User | undefined> {
        const label = `user ${id} } {`;
        return this.items.find((item) => item.id === id && label);
    }

    static create = (items: User[]) => new Repo(items);
}

export function helper(value: string): void {
    const inner = () => value;
    console.log(inner());
}

export const MAX_ITEMS = 100;
export const load = async () => helper("x");
"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::TypeScript),
            vec![
                "interface User 1-4",
                "property id 2-2 in User",
                "method name 3-3 in User",
                "type Id 6-6",
                "enum Color 8-11",
                "class Repo 13-26",
                "property items 14-14 in Repo",
                "method constructor 16-18 in Repo",
                "method find 20-23 in Repo",
                "method create 25-25 in Repo",
                "function helper 28-31",
                "const MAX_ITEMS 33-33",
                "function load 34-34",
            ]
        );
    }

    #[test]
    fn javascript_outline_reports_functions_classes_and_members() {
        let source = r#"const greet = (name) => {
    return `hello ${name} { not a brace`;
};

class Counter {
    #count = 0;

    increment() {
        this.#count += 1;
        return this.#count;
    }

    get value() {
        return this.#count;
    }
}

function plain(a, b) {
    return a + b;
}
"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::JavaScript),
            vec![
                "function greet 1-3",
                "class Counter 5-16",
                "property #count 6-6 in Counter",
                "method increment 8-11 in Counter",
                "method value 13-15 in Counter",
                "function plain 18-20",
            ]
        );
    }

    #[test]
    fn python_outline_uses_indentation_and_ignores_docstrings() {
        let source = r#"import os

class Greeter:
    """Docstring with def fake(): pass"""

    greeting = "hi"

    def hello(self, name):
        def shout():
            return name.upper()
        return shout()

    async def bye(self):
        pass


def top_level():
    return 1
"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Python),
            vec![
                "class Greeter 3-14",
                "method hello 8-11 in Greeter",
                "method bye 13-14 in Greeter",
                "function top_level 17-18",
            ]
        );
    }

    #[test]
    fn go_outline_reports_types_receivers_and_grouped_declarations() {
        let source = r#"package main

type Server struct {
	name string
}

type Handler interface {
	Serve()
}

type (
	Alias int
	Pair  struct {
		A int
	}
)

func NewServer(name string) *Server {
	return &Server{name: name}
}

func (s *Server) Name() string {
	return s.name
}
"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Go),
            vec![
                "struct Server 3-5",
                "interface Handler 7-9",
                "type Alias 12-12",
                "struct Pair 13-15",
                "function NewServer 18-20",
                "method Name 22-24 in Server",
            ]
        );
    }

    #[test]
    fn swift_outline_reports_types_extensions_and_members() {
        let source = r#"import Foundation

protocol Shape {
    func area() -> Double
}

struct Circle: Shape {
    let radius: Double

    func area() -> Double {
        return .pi * radius * radius
    }
}

extension Circle {
    var diameter: Double {
        radius * 2
    }
}

final class Drawing {
    private var shapes: [Shape] = []

    init(shapes: [Shape]) {
        self.shapes = shapes
    }

    func totalArea() -> Double {
        shapes.reduce(0) { $0 + $1.area() }
    }
}
"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Swift),
            vec![
                "protocol Shape 3-5",
                "method area 4-4 in Shape",
                "struct Circle 7-13",
                "const radius 8-8 in Circle",
                "method area 10-12 in Circle",
                "extension Circle 15-19",
                "property diameter 16-18 in Circle",
                "class Drawing 21-31",
                "property shapes 22-22 in Drawing",
                "initializer init 24-26 in Drawing",
                "method totalArea 28-30 in Drawing",
            ]
        );
    }

    #[test]
    fn java_outline_reports_types_methods_and_nested_containers() {
        let source = r#"package demo;

// class Fake { void nope() {} }
public class Outer {
    public static class Inner {
        public Inner() {
            String s = "class Fake2 { }";
        }

        public int value() {
            char brace = '{';
            return 1;
        }
    }

    /* public void ghost() {} */
    public record Point(int x, int y) {
        public int sum() {
            return x + y;
        }
    }

    public enum Mode {
        ON, OFF;

        public boolean isOn() {
            return this == ON;
        }
    }

    public @interface Tag {
        String value();
    }

    public interface Calc {
        int add(int a, int b);
    }

    private final String text = """
            brace { }
            class Fake3 {}
            """;

    public Outer() {
    }

    public String label() {
        String block = """
                } not a brace {
                """;
        return text;
    }
}
"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Java),
            vec![
                "class Outer 4-53",
                "class Inner 5-14 in Outer",
                "method Inner 6-8 in Inner",
                "method value 10-13 in Inner",
                "record Point 17-21 in Outer",
                "method sum 18-20 in Point",
                "enum Mode 23-29 in Outer",
                "method isOn 26-28 in Mode",
                "annotation Tag 31-33 in Outer",
                "interface Calc 35-37 in Outer",
                "method Outer 44-45 in Outer",
                "method label 47-52 in Outer",
            ]
        );
    }

    #[test]
    fn kotlin_properties_stay_single_line_and_locals_are_skipped() {
        // Shape taken from a real Kotlin class: constructor properties precede the class body,
        // functions are named get/set, and function bodies declare local vals.
        let source = r#"class Configuration(
    private val file: File,
    private val defaultPath: String? = null,
) {
    private val logger = LoggerFactory.getLogger("x")
    private val cache = buildMap {
        put("a", 1)
    }

    fun set(path: String, value: Any?) {
        val sections = path.split(".")
        var current = sections
    }

    fun get(path: String): Any? {
        val sections = path.split(".")
        return sections
    }
}
"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Kotlin),
            vec![
                "class Configuration 1-19",
                "property file 2-2 in Configuration",
                "property defaultPath 3-3 in Configuration",
                "property logger 5-5 in Configuration",
                "property cache 6-8 in Configuration",
                "method set 10-13 in Configuration",
                "method get 15-18 in Configuration",
            ]
        );
    }

    #[test]
    fn c_struct_variables_are_not_type_definitions() {
        let source = r#"typedef struct node {
    int value;
} node_t;

struct node *make_node(int value) {
    struct attrlist req = {0};
    struct stat st;
    return 0;
}
"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Cpp),
            vec!["struct node 1-3", "function make_node 5-9"]
        );
    }

    #[test]
    fn kotlin_outline_reports_types_functions_and_nested_containers() {
        let source = r#"package demo

// class Fake { fun nope() {} }
data class Config(val name: String) {
    val label: String = "class Fake2 { }"

    fun describe(): String {
        val raw = """
            } class Fake3 {
            """
        return raw
    }
}

object Registry {
    val table = mapOf<String, Int>()
}

class Outer {
    companion object {
        fun create(): Outer = Outer()
    }

    enum class Kind {
        A, B;

        fun shout(): String {
            return name.lowercase()
        }
    }

    sealed class Result {
        data class Ok(val value: Int) : Result()
        data object Empty : Result()
    }

    value class Token(val raw: String)

    fun make(): Config {
        return Config("x")
    }
}

typealias Handler = (Int) -> Unit

fun interface Greeter {
    fun greet(): String
}

fun topLevel(): Int {
    /* fun ghost() {} */
    return 1
}
"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Kotlin),
            vec![
                "class Config 4-13",
                "property label 5-5 in Config",
                "method describe 7-12 in Config",
                "object Registry 15-17",
                "property table 16-16 in Registry",
                "class Outer 19-42",
                "object companion 20-22 in Outer",
                "method create 21-21 in companion",
                "enum Kind 24-30 in Outer",
                "method shout 27-29 in Kind",
                "class Result 32-35 in Outer",
                "class Ok 33-33 in Result",
                "object Empty 34-34 in Result",
                "class Token 37-37 in Outer",
                "method make 39-41 in Outer",
                "type Handler 44-44",
                "interface Greeter 46-48",
                "method greet 47-47 in Greeter",
                "function topLevel 50-53",
            ]
        );
    }

    #[test]
    fn cpp_outline_reports_types_namespaces_and_definitions() {
        let source = r#"#include <string>

// class Fake { void ghost() {} }
namespace demo {
class Outer {
public:
    class Inner {
    public:
        Inner();
        int value() {
            char brace = '{';
            const char* s = "class Fake2 { }";
            return 1;
        }
    };

    void declared();

    int compute(int x) {
        const char* raw = R"tag(b } { )tag";
        return x;
    }
};

struct Point {
    int x;
    int y;
    int sum() const {
        return x + y;
    }
};

union Number {
    int i;
    float f;
};

enum class Mode {
    On,
    Off
};

void declaredOnly();

int helper(int x);
} // namespace demo

int demo::Outer::valueImpl() {
    return 2;
}

int freeFunction(int x) {
    std::string text = R"( { } class Fake3 )";
    /* int ghost() { return 0; } */
    return x;
}
"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Cpp),
            vec![
                "namespace demo 4-46",
                "class Outer 5-23 in demo",
                "class Inner 7-15 in Outer",
                "method value 10-14 in Inner",
                "method compute 19-22 in Outer",
                "struct Point 25-31 in demo",
                "method sum 28-30 in Point",
                "union Number 33-36 in demo",
                "enum Mode 38-41 in demo",
                "method valueImpl 48-50 in Outer",
                "function freeFunction 52-56",
            ]
        );
    }

    #[test]
    fn csharp_outline_reports_types_methods_and_file_scoped_namespace() {
        let source = r#"// class Fake { void Nope() {} }
namespace Demo.App;

public class Outer
{
    public class Inner
    {
        public Inner()
        {
            string s = "class Fake2 { }";
        }

        public int Value()
        {
            char brace = '{';
            string raw = @" } class Fake3 { ";
            return 1;
        }
    }

    public record Point(int X, int Y)
    {
        public int Sum()
        {
            return X + Y;
        }
    }

    public enum Mode
    {
        On,
        Off
    }

    public interface Calc
    {
        int Add(int a, int b);
    }

    public struct Pair
    {
        public int X;
        public int Sum() => X;
    }

    private string Multiline = @"
        } not a brace {
        ";

    private string Raw = """
        } class Fake4 {
        """;

    public Outer(string text)
    {
        Text = text;
    }

    public string Text { get; set; }

    public string Label()
    {
        return Multiline;
    }
}
"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::CSharp),
            vec![
                "namespace Demo.App 2-2",
                "class Outer 4-65",
                "class Inner 6-19 in Outer",
                "method Inner 8-11 in Inner",
                "method Value 13-18 in Inner",
                "record Point 21-27 in Outer",
                "method Sum 23-26 in Point",
                "enum Mode 29-33 in Outer",
                "interface Calc 35-38 in Outer",
                "struct Pair 40-44 in Outer",
                "method Outer 54-57 in Outer",
                "method Label 61-64 in Outer",
            ]
        );
    }

    #[test]
    fn mask_source_ignores_java_comments_and_text_blocks() {
        let source = r#"public class Demo {
            // void ghost() { return; }
            /* class Ghost { } */
            String s = "class Ghost2 { }";
            char c = '{';
            String block = """
                    } class Ghost3 {
                    """;
            int real() { return 1; }
        }"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Java),
            vec!["class Demo 1-10", "method real 9-9 in Demo"],
        );
    }

    #[test]
    fn mask_source_ignores_kotlin_comments_and_triple_quotes() {
        let source = r#"class Demo {
            // fun ghost() { }
            /* class Ghost { } */
            val s = "class Ghost2 { }"
            val raw = """
                } object Ghost3 {
                """
            fun real() { println('{') }
        }"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Kotlin),
            vec![
                "class Demo 1-9",
                "property s 4-4 in Demo",
                "property raw 5-5 in Demo",
                "method real 8-8 in Demo",
            ],
        );
    }

    #[test]
    fn mask_source_ignores_cpp_comments_chars_and_raw_strings() {
        let source = r#"namespace demo {
        // void ghost() { }
        /* class Ghost { } */
        class Demo {
            char c = '{';
            const char* s = "class Ghost2 { }";
            const char* raw = R"tag( } class Ghost3 { )tag";
            int real() { return 1; }
        };
        }"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::Cpp),
            vec![
                "namespace demo 1-10",
                "class Demo 4-9 in demo",
                "method real 8-8 in Demo",
            ],
        );
    }

    #[test]
    fn mask_source_ignores_csharp_comments_verbatim_and_raw_strings() {
        let source = r#"namespace Demo;
        // void Ghost() { }
        /* class Ghost { } */
        class Demo {
            string s = "class Ghost2 { }";
            char c = '{';
            string verbatim = @" } class Ghost3 { "
            string raw = """
                } class Ghost4 {
                """;
            int Real() { return 1; }
        }"#;
        assert_eq!(
            outline_lines(source, OutlineLanguage::CSharp),
            vec![
                "namespace Demo 1-1",
                "class Demo 4-12",
                "method Real 11-11 in Demo"
            ],
        );
    }

    #[test]
    fn get_outline_and_find_symbols_check_readable_paths() {
        let dir = tempfile::tempdir().expect("dir");
        let policy = policy(dir.path());

        enforce_builtin_policy(&policy, "getOutline", &json!({ "path": "src/a.rs" }))
            .expect("in-scope outline");
        let err = enforce_builtin_policy(&policy, "getOutline", &json!({ "path": ".env" }))
            .expect_err("sensitive outline target");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");

        enforce_builtin_policy(&policy, "findSymbols", &json!({ "query": "Foo" }))
            .expect("workspace-wide symbol search");
        enforce_builtin_policy(
            &policy,
            "findSymbols",
            &json!({ "query": "Foo", "path": "src", "kind": "struct" }),
        )
        .expect("in-scope symbol search");
        let err = enforce_builtin_policy(
            &policy,
            "findSymbols",
            &json!({ "query": "Foo", "path": ".env" }),
        )
        .expect_err("sensitive symbol search root");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");
        let err = enforce_builtin_policy(&policy, "findSymbols", &json!({ "query": "  " }))
            .expect_err("empty query");
        assert!(err.to_string().contains("query"), "{err}");
    }
}
