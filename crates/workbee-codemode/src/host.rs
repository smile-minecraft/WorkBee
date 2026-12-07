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
use workbee_core::{PolicyEngine, PolicyProfile};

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
            if policy.profile() != PolicyProfile::Editor {
                return Err(CodeModeError::PolicyDenied {
                    tool: format!("tools.{tool_name}"),
                    reason: "publishPr is only permitted under editor profile".to_string(),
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
    use workbee_core::{PolicyConfig, PresetsConfig};

    fn policy(root: &Path) -> PolicyEngine {
        PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: root.to_path_buf(),
            scope_paths: vec!["src/**".to_string()],
            session_temp_dir: None,
            allow_in_place: true,
            allow_network: false,
            presets: PresetsConfig::default(),
            mcp_allowlist: Default::default(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
        })
        .expect("policy")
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
}
