//! Broker-backed host tools: filesystem access, text search, symbol outlines,
//! read-only git inspection, patch application and preset execution.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use workbee_codemode::host::{
    EditOperation, FindSymbolsRequest, GetOutlineRequest, GitDiffRequest, GitLogRequest,
    GitRestoreRequest, GitShowRequest, OutlineLanguage, OutlineSymbol, ReadFilesRequest,
    parse_outline, split_patch_sections, validate_git_commit_rev, validate_git_revision,
};
use workbee_codemode::{
    ApplyPatchRequest, CodeModeError, DeleteFileRequest, DiagnosticsRequest, EditFileRequest,
    HostFuture, HostTools, ListFilesRequest, MoveFileRequest, PublishPrRequest, ReadFileRequest,
    ReadSkillRequest, ReadSpillRequest, RunPresetRequest, SearchTextRequest, WriteFileRequest,
};
use workbee_core::{NoOpDecision, NoOpGuard, PolicyEngine, SessionSpillGuard};
use workbee_sandbox::SandboxRunner;

use crate::cache::{CacheEntry, CacheKey, FileKey, FileStamp, ReadCache, SnapshotStamp};
use crate::scheduler::Scheduler;
use crate::session::SessionMeter;

use super::{diagnostics, preset_runner, publish_pr, truncate_chars};

/// Broker-backed implementation of the Code Mode host callbacks.
#[derive(Debug)]
pub(super) struct BrokerHostTools {
    /// Broker event broadcast, used to ask the ACP client to confirm `tools.publishPr`.
    pub(super) events: tokio::sync::broadcast::Sender<crate::protocol::EventFrame>,

    pub(super) workspace: PathBuf,
    pub(super) spills_dir: PathBuf,
    pub(super) policy: Arc<PolicyEngine>,
    pub(super) cache: Arc<ReadCache>,
    /// Read-cache inserts this session attempted but the byte budget or per-file ceiling
    /// rejected.
    pub(super) cache_rejections: Arc<AtomicU64>,
    pub(super) snapshot: SnapshotStamp,
    pub(super) scheduler: Arc<Scheduler>,
    pub(super) sandbox: Arc<SandboxRunner>,
    pub(super) meter: Arc<SessionMeter>,
    pub(super) cancel: CancellationToken,
    pub(super) env: BTreeMap<String, String>,
    pub(super) skill_dirs: Vec<PathBuf>,
    pub(super) home_dir: Option<PathBuf>,
    /// `[limits].preset_timeout_secs`: ceiling for one `tools.runPreset` command.
    pub(super) preset_timeout: Duration,
    /// Wall-clock end of the session; no preset may outlive it.
    pub(super) session_deadline: tokio::time::Instant,
    /// Whether `tools.publishPr` may run: a broker-managed worktree, or an external linked
    /// worktree reused in place.
    pub(super) can_publish_pr: bool,
    pub(super) branch_name: Option<String>,
    pub(super) base_commit: Option<String>,
    pub(super) published_pr: Arc<std::sync::Mutex<Option<String>>>,
    pub(super) spill_read_max_lines: usize,
    /// Session spill directory shared with `execute_code`, so `runPreset` output is bounded too.
    pub(super) spill_guard: SessionSpillGuard,
    /// Cross-turn exploration guard shared by every host tool call of this session.
    pub(super) exploration: Arc<std::sync::Mutex<NoOpGuard>>,
    /// Broker session id, carried so `tools.publishPr` can attribute its confirmation ask.
    pub(super) session_id: String,
    /// Set only for ACP sessions with `[acp] confirm_publish_pr` on: `tools.publishPr` waits
    /// for the owning ACP client's answer before pushing. `None` (MCP/CLI/default) never asks.
    pub(super) publish_confirmations:
        Option<Arc<crate::agent::confirmations::PublishConfirmations>>,
}

/// Maximum symbols reported by one `tools.getOutline` call.
const MAX_OUTLINE_SYMBOLS: usize = 1000;
/// Maximum symbols reported by one `tools.findSymbols` call.
const FIND_SYMBOLS_MAX_RESULTS: usize = 100;
/// Matches kept while ranking one `tools.findSymbols` search.
const FIND_SYMBOLS_MAX_MATCHES: usize = 2000;
/// Files parsed by one `tools.findSymbols` search.
const FIND_SYMBOLS_MAX_FILES: usize = 2000;
/// Largest file `tools.findSymbols` reads (the same ceiling ripgrep searches with).
const MAX_SYMBOL_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Context lines `tools.searchText` accepts before and after each hit.
const MAX_SEARCH_CONTEXT_LINES: usize = 20;
/// Longest single hit or context line `tools.searchText` returns.
const MAX_SEARCH_LINE_CHARS: usize = 500;
/// Byte budget of the hits one `tools.searchText` call may return.
const MAX_SEARCH_OUTPUT_BYTES: usize = 128 * 1024;
/// Default hits one `tools.readSpill` search returns; `maxResults` can raise it to the cap below.
const DEFAULT_SPILL_SEARCH_RESULTS: usize = 50;
/// Hard ceiling on hits one `tools.readSpill` search returns.
const MAX_SPILL_SEARCH_RESULTS: usize = 200;
/// Default context lines kept around each `tools.readSpill` search hit.
const DEFAULT_SPILL_SEARCH_CONTEXT: usize = 2;
/// Compile-size ceiling for a `tools.readSpill` regex search, bounding ReDoS/memory risk.
const MAX_SPILL_REGEX_BYTES: usize = 1024 * 1024;
/// Files `tools.readFiles` loads concurrently; more ranges never open more descriptors.
/// The same bound caps candidate parsing in `tools.findSymbols`.
const MAX_PARALLEL_FILE_READS: usize = 16;
/// Hard ceiling on files one tree walk collects before sorting and truncating.
///
/// Every caller passes a smaller `max_results`; this only guards a pathological tree from
/// unbounded memory while still collecting enough entries that the sorted truncation to
/// `max_results` is the caller's real limit.
const WALK_HARD_MAX_FILES: usize = 100_000;
/// Nearest entries named when a read tool's path does not exist.
const NOT_FOUND_MAX_SUGGESTIONS: usize = 5;
/// Change locations one mutating call reports before summarizing the rest.
const MAX_REPORTED_CHANGES: usize = 20;
/// Context lines reported before and after each change.
const MAX_CHANGE_PREVIEW_LINES: usize = 2;
/// Longest single preview line reported per change.
const MAX_CHANGE_PREVIEW_CHARS: usize = 200;

/// One `tools.searchText` request, shared by the ripgrep and Rust fallback paths.
struct SearchOptions<'a> {
    query: &'a str,
    glob: Option<&'a str>,
    max_results: usize,
    context_lines: usize,
    files_only: bool,
    case_sensitive: bool,
    multiline: bool,
}

/// Outcome of one `rg` invocation, distinguishing "`rg` is unavailable" (go straight to the Rust
/// fallback walker) from "the query is not a valid regex" (retry once with `--fixed-strings`).
enum RgRun {
    Hits { hits: Vec<Value>, truncated: bool },
    Files { files: Vec<String>, truncated: bool },
    NotFound,
    RegexError,
}

/// Hard cap on raw stdout of one read-only git invocation.
///
/// Status and path listings are parsed, so a truncated stream is an error there; the diff text
/// is bounded again by [`GIT_TOOL_MAX_DIFF_BYTES`] before it reaches Code Mode.
const GIT_TOOL_RAW_OUTPUT_CAP: usize = 8 * 1024 * 1024;

/// Display cap on the git diff text returned to Code Mode.
const GIT_TOOL_MAX_DIFF_BYTES: usize = 256 * 1024;

/// Default number of commits returned by `tools.gitLog`.
const GIT_LOG_DEFAULT_LIMIT: usize = 20;

/// Maximum number of commits one `tools.gitLog` call may return.
const GIT_LOG_MAX_LIMIT: usize = 200;

/// Display cap on the commit body returned by one `tools.gitShow` call.
const GIT_SHOW_MAX_BODY_BYTES: usize = 16 * 1024;

/// Raw blob cap for one `tools.gitShow` file-mode read, before line slicing.
const GIT_SHOW_MAX_BLOB_BYTES: usize = 2 * 1024 * 1024;

/// Display cap on the historical file text returned by one `tools.gitShow` call.
const GIT_SHOW_MAX_CONTENT_BYTES: usize = 256 * 1024;

/// Byte-bounded stdout of one read-only git invocation.
struct GitCommandOutput {
    stdout: Vec<u8>,
    truncated: bool,
}

impl RgRun {
    /// Converts a completed run; `None` means the caller must retry or fall back.
    fn into_value(self) -> Option<Value> {
        match self {
            Self::Hits { hits, truncated } => Some(search_hits_value(hits, truncated)),
            Self::Files { files, truncated } => Some(search_files_value(files, truncated)),
            Self::NotFound | Self::RegexError => None,
        }
    }
}

/// Result payload of a text search.
fn search_hits_value(hits: Vec<Value>, truncated: bool) -> Value {
    let mut value = json!({ "hits": hits, "total": hits.len() });
    if truncated {
        value["truncated"] = Value::Bool(true);
    }
    value
}

/// Result payload of a file-only text search.
fn search_files_value(files: Vec<String>, truncated: bool) -> Value {
    let mut value = json!({ "files": files, "total": files.len() });
    if truncated {
        value["truncated"] = Value::Bool(true);
    }
    value
}

/// 1-based inclusive line range of one changed region in the final text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChangeRange {
    start_line: usize,
    end_line: usize,
}

/// Line number (1-based) of the line containing byte `offset`.
///
/// Counts newlines on raw bytes so an offset inside a multi-byte UTF-8
/// character does not panic on a non-char-boundary `&str` slice.
fn line_at(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset.min(text.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

/// Maps a byte span of `text` to its 1-based inclusive line range.
fn byte_span_to_range(text: &str, start: usize, end: usize) -> ChangeRange {
    let start_line = line_at(text, start);
    let end_line = if end > start {
        line_at(text, end.saturating_sub(1))
    } else {
        start_line
    };
    ChangeRange {
        start_line,
        end_line: end_line.max(start_line),
    }
}

/// Bounded snippet of the changed lines plus up to [`MAX_CHANGE_PREVIEW_LINES`] of context
/// before and after, each line char-truncated.
fn change_preview(text: &str, range: ChangeRange) -> (Vec<String>, Vec<String>, Vec<String>) {
    let lines: Vec<&str> = text.lines().collect();
    let before_start = range
        .start_line
        .saturating_sub(1 + MAX_CHANGE_PREVIEW_LINES);
    let before: Vec<String> = (before_start..range.start_line.saturating_sub(1))
        .filter_map(|index| lines.get(index))
        .map(|line| truncate_chars(line, MAX_CHANGE_PREVIEW_CHARS))
        .collect();
    let changed: Vec<String> = (range.start_line..=range.end_line)
        .filter_map(|line| line.checked_sub(1).and_then(|index| lines.get(index)))
        .take(MAX_CHANGE_PREVIEW_LINES)
        .map(|line| truncate_chars(line, MAX_CHANGE_PREVIEW_CHARS))
        .collect();
    let after_end = (range.end_line + MAX_CHANGE_PREVIEW_LINES).min(lines.len());
    let after: Vec<String> = (range.end_line..after_end)
        .filter_map(|index| lines.get(index))
        .map(|line| truncate_chars(line, MAX_CHANGE_PREVIEW_CHARS))
        .collect();
    (before, changed, after)
}

/// Renders one reported change: its line range plus a bounded before/changed/after snippet.
fn change_entry(path: Option<&str>, text: &str, range: ChangeRange) -> Value {
    let (before, changed, after) = change_preview(text, range);
    let mut entry = json!({
        "startLine": range.start_line,
        "endLine": range.end_line,
    });
    if let Some(path) = path {
        entry["path"] = Value::String(path.to_string());
    }
    if !before.is_empty() {
        entry["before"] = json!(before);
    }
    if !changed.is_empty() {
        entry["changed"] = json!(changed);
    }
    if !after.is_empty() {
        entry["after"] = json!(after);
    }
    entry
}

/// Renders up to [`MAX_REPORTED_CHANGES`] change entries and whether the list was cut.
fn change_entries<'a>(
    path: Option<&str>,
    text: &str,
    ranges: impl IntoIterator<Item = &'a ChangeRange>,
) -> (Vec<Value>, bool) {
    let mut ranges: Vec<ChangeRange> = ranges.into_iter().copied().collect();
    ranges.sort_by_key(|range| (range.start_line, range.end_line));
    let truncated = ranges.len() > MAX_REPORTED_CHANGES;
    let entries = ranges
        .into_iter()
        .take(MAX_REPORTED_CHANGES)
        .map(|range| change_entry(path, text, range))
        .collect();
    (entries, truncated)
}

/// Bounds a full-file diff payload to the side-channel/text ceiling.
fn bounded_diff_text(text: &str) -> (String, bool) {
    const LIMIT: usize = 64 * 1024;
    if text.len() <= LIMIT {
        return (text.to_string(), false);
    }
    let mut cut = LIMIT;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    (text[..cut].to_string(), true)
}

fn diff_payload(original: Option<&str>, updated: &str) -> (Option<String>, Option<String>, bool) {
    let (old, old_truncated) = original
        .map(bounded_diff_text)
        .unwrap_or((String::new(), false));
    let (new, new_truncated) = bounded_diff_text(updated);
    (
        original.map(|_| old),
        Some(new),
        old_truncated || new_truncated,
    )
}

/// Ranks a symbol name against the query: exact, case-insensitive exact, prefix, substring.
fn symbol_rank(name: &str, query: &str, query_lower: &str) -> u8 {
    if name == query {
        0
    } else if name.eq_ignore_ascii_case(query) {
        1
    } else if name.to_ascii_lowercase().starts_with(query_lower) {
        2
    } else {
        3
    }
}

/// Returns whether `haystack` contains `needle`, folding ASCII case only.
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    needle.len() <= haystack.len()
        && haystack
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

impl BrokerHostTools {
    fn cache_key(
        &self,
        tool_name: &str,
        args: &Value,
    ) -> Result<CacheKey, workbee_core::CoreError> {
        CacheKey::new(&self.workspace, self.snapshot.clone(), tool_name, args)
            .map_err(|err| workbee_core::CoreError::Config(err.to_string()))
    }

    fn cached(&self, key: &CacheKey) -> Option<Value> {
        match self.cache.get_result(key) {
            Some(entry) => {
                self.meter.record_cache_hit();
                serde_json::from_slice(&entry.payload).ok()
            }
            None => {
                self.meter.record_cache_miss();
                None
            }
        }
    }

    fn remember(&self, key: CacheKey, value: &Value) {
        if let Ok(payload) = serde_json::to_vec(value)
            && !self.cache.insert_result(key, CacheEntry::new(payload))
        {
            self.cache_rejections.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one read-only call in the cross-turn exploration guard.
    fn exploration_check(&self, target: &str, range: Option<(usize, usize)>) -> NoOpDecision {
        let mut guard = self
            .exploration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.check_exploration(target, range)
    }

    /// Forgets exploration history after a mutation, so re-reading a changed file is not a loop.
    pub(super) fn exploration_mutation(&self) {
        let mut guard = self
            .exploration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.record_mutation();
    }

    /// A `git` command pinned to this session's workspace with no pager, no terminal prompt and
    /// no optional index locks, so inspection can never write to the repository.
    fn git_command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("git");
        cmd.arg("--no-pager")
            .arg("-C")
            .arg(&self.workspace)
            // A repository's own config must not run commands behind a read-only inspection.
            .arg("-c")
            .arg("core.fsmonitor=false")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    /// Runs one read-only git command under the session timeout and cancellation.
    ///
    /// The raw stdout is returned byte-bounded by [`GIT_TOOL_RAW_OUTPUT_CAP`]; callers decide
    /// whether a truncated stream is an error (metadata that must be parsed) or a display cap.
    async fn run_git_readonly(
        &self,
        tool: &str,
        args: &[&str],
    ) -> Result<GitCommandOutput, CodeModeError> {
        let mut cmd = self.git_command();
        cmd.args(args);
        let timeout = self.preset_timeout.min(Duration::from_secs(15));
        let output = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(CodeModeError::Cancelled),
            res = tokio::time::timeout(timeout, cmd.output()) => match res {
                Ok(Ok(output)) => output,
                Ok(Err(err)) => {
                    return Err(CodeModeError::HostToolError {
                        tool: tool.to_string(),
                        message: format!("failed to launch git: {err}"),
                    });
                }
                Err(_) => {
                    return Err(CodeModeError::HostToolError {
                        tool: tool.to_string(),
                        message: format!("git timed out after {}s", timeout.as_secs().max(1)),
                    });
                }
            },
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(CodeModeError::HostToolError {
                tool: tool.to_string(),
                message: format!(
                    "git {} failed ({}): {}",
                    args.join(" "),
                    output.status,
                    stderr.trim()
                ),
            });
        }
        let truncated = output.stdout.len() > GIT_TOOL_RAW_OUTPUT_CAP;
        let mut stdout = output.stdout;
        stdout.truncate(GIT_TOOL_RAW_OUTPUT_CAP);
        Ok(GitCommandOutput { stdout, truncated })
    }

    /// Drops one file's cached text after this session rewrote it.
    ///
    /// Only that file's entry goes away: its stamp already proved whether it changed, while every
    /// other file of the same worktree keeps its cached text. Query results are retired for the
    /// whole workspace because a new file name or a changed line can appear in their answers.
    fn invalidate_path(&self, path: &Path) {
        self.cache.invalidate_file(&self.workspace, path);
    }

    /// Workspace-relative display form of `path` (absolute when it lives outside the workspace).
    fn display_path(&self, path: &Path) -> String {
        path.strip_prefix(&self.workspace)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned()
    }

    /// Result of a read tool whose target does not exist.
    ///
    /// Only called after `policy.check_read` accepted the path, so the answer can never disclose
    /// an out-of-scope or sensitive target: suggestions run through the same policy and skip
    /// symlinks, whose names say nothing about their targets.
    fn not_found_value(&self, requested: &str, resolved: &Path) -> Value {
        json!({
            "notFound": requested,
            "suggestions": self.path_suggestions(resolved),
        })
    }

    /// Result of a `tools.searchText` whose target path does not exist.
    ///
    /// The answer carries the empty fields of a successful search — `hits`, `total`,
    /// `truncated`, plus `files` for a `filesOnly` search — so a script can map over its
    /// results instead of tripping over a missing property, while `notFound` and `suggestions`
    /// still say which path was missing and what exists nearby.
    fn search_not_found_value(&self, requested: &str, resolved: &Path, files_only: bool) -> Value {
        let suggestions = self.path_suggestions(resolved);
        let mut value = json!({
            "notFound": requested,
            "suggestions": suggestions,
            "hits": [],
            "total": 0,
            "truncated": false,
        });
        if files_only {
            value["files"] = Value::Array(Vec::new());
        }
        value
    }

    /// Up to [`NOT_FOUND_MAX_SUGGESTIONS`] existing entries near a missing path, best match first.
    fn path_suggestions(&self, resolved: &Path) -> Vec<String> {
        // Walk up to the nearest existing directory: both the file and some of its parents may
        // be missing (e.g. `src/util/helpers.rs` when only `src/` exists).
        let mut dir = resolved.parent().unwrap_or(resolved).to_path_buf();
        while !dir.is_dir() {
            if !dir.pop() {
                return Vec::new();
            }
        }
        let requested = resolved
            .file_name()
            .map(|name| name.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut scored: Vec<(u8, String)> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                // A directory entry's own name is what gets suggested; symlinks are skipped
                // because their target is unvalidated.
                if entry.file_type().ok()?.is_symlink() || self.policy.is_sensitive(&path) {
                    return None;
                }
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                let rank = if name == requested {
                    0
                } else if name.contains(&requested) || requested.contains(&name) {
                    1
                } else if !requested.is_empty()
                    && name
                        .chars()
                        .zip(requested.chars())
                        .take_while(|(a, b)| a == b)
                        .count()
                        >= 2
                {
                    2
                } else {
                    3
                };
                Some((rank, self.display_path(&path)))
            })
            .collect();
        scored.sort();
        scored.dedup_by(|a, b| a.1 == b.1);
        scored
            .into_iter()
            .take(NOT_FOUND_MAX_SUGGESTIONS)
            .map(|(_, path)| path)
            .collect()
    }

    /// Whole-file text of `path`, or `None` when the file does not exist.
    ///
    /// Any other I/O failure stays an error: only a missing file becomes a `notFound` answer.
    async fn load_optional_text(&self, path: &Path) -> Result<Option<Arc<str>>, CodeModeError> {
        match tokio::fs::symlink_metadata(path).await {
            Ok(_) => self.load_file_text(path).await.map(Some),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(CodeModeError::Core(workbee_core::CoreError::Io {
                path: path.to_path_buf(),
                source,
            })),
        }
    }

    /// Loads several distinct files with at most [`MAX_PARALLEL_FILE_READS`] in flight,
    /// preserving request order.
    async fn load_texts_bounded(
        &self,
        paths: &[PathBuf],
    ) -> Result<Vec<Option<Arc<str>>>, CodeModeError> {
        use futures::StreamExt;
        use futures::future::BoxFuture;

        // Each path is moved into its future so the future borrows only `self`: a closure
        // returning a future that borrows its argument is not general enough for `buffered`.
        let host = self;
        let mut stream = futures::stream::iter(paths.iter().cloned().map(|path| {
            let future: BoxFuture<'_, Result<Option<Arc<str>>, CodeModeError>> =
                Box::pin(async move { host.load_optional_text(&path).await });
            future
        }))
        .buffered(MAX_PARALLEL_FILE_READS);
        let mut texts = Vec::with_capacity(paths.len());
        while let Some(text) = stream.next().await {
            texts.push(text?);
        }
        Ok(texts)
    }

    /// Collects the files under `root` with the ignore-aware walker, off the async threads.
    ///
    /// `.gitignore` / `.ignore` / git exclude rules apply, hidden entries are included, `.git/`
    /// is pruned, symlinks are never followed and sensitive paths are skipped. The walk is
    /// collected in full (bounded by [`WALK_HARD_MAX_FILES`]), sorted, and only then truncated
    /// to `max_results`, so the same tree always yields the same prefix.
    async fn walk_files(&self, root: &Path, max_results: usize) -> Result<Vec<PathBuf>, String> {
        self.walk_files_with(root, max_results, false).await
    }

    /// [`Self::walk_files`] with ignore rules optionally disabled (`tools.listFiles`
    /// `includeIgnored`); `.git/`, sensitive paths and symlinks stay excluded either way.
    async fn walk_files_with(
        &self,
        root: &Path,
        max_results: usize,
        include_ignored: bool,
    ) -> Result<Vec<PathBuf>, String> {
        let root = root.to_path_buf();
        let policy = Arc::clone(&self.policy);
        tokio::task::spawn_blocking(move || {
            Self::walk_tree(&root, max_results, include_ignored, &policy)
        })
        .await
        .map_err(|err| err.to_string())?
    }

    /// Synchronous ignore-aware tree walk, run on the blocking pool by [`Self::walk_files_with`]
    /// so no async worker ever blocks on directory reads.
    fn walk_tree(
        root: &Path,
        max_results: usize,
        include_ignored: bool,
        policy: &PolicyEngine,
    ) -> Result<Vec<PathBuf>, String> {
        // `rg` accepts a file as its search root; mirror that instead of failing with
        // "Not a directory" when the caller targets a single file.
        if root.is_file() {
            return Ok(vec![root.to_path_buf()]);
        }
        // A missing root stays an error (callers turn an *explicit* missing path into a
        // `notFound` result before walking); per-entry errors below are skipped like the old
        // `read_dir` flattening did.
        std::fs::symlink_metadata(root).map_err(|err| err.to_string())?;
        let mut builder = ignore::WalkBuilder::new(root);
        builder
            .hidden(false)
            .follow_links(false)
            .git_ignore(!include_ignored)
            .git_global(!include_ignored)
            .git_exclude(!include_ignored)
            .ignore(!include_ignored)
            .parents(!include_ignored)
            .sort_by_file_path(|a, b| a.cmp(b))
            // `rg --hidden` descends into `.git/`; prune it explicitly at every level.
            .filter_entry(|entry| entry.file_name() != std::ffi::OsStr::new(".git"));
        let mut files = Vec::new();
        for entry in builder.build() {
            let Ok(entry) = entry else {
                continue;
            };
            // Like `rg`, never follow symlinks: a link's own name says nothing about whether
            // its target is sensitive or even inside the workspace.
            let Some(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let path = entry.into_path();
            let relative = path.strip_prefix(root).unwrap_or(&path);
            if relative
                .components()
                .any(|component| component.as_os_str() == ".git")
            {
                continue;
            }
            if policy.is_sensitive(&path) {
                continue;
            }
            files.push(path);
            if files.len() >= WALK_HARD_MAX_FILES {
                break;
            }
        }
        files.sort();
        files.truncate(max_results);
        Ok(files)
    }

    /// Runs ripgrep once for `tools.searchText`.
    ///
    /// Returns [`RgRun::NotFound`] when `rg` is not installed and [`RgRun::RegexError`] when the
    /// query is not a valid regex, so the caller can retry with `--fixed-strings` or fall back to
    /// the Rust walker.
    async fn run_rg(
        &self,
        root: &Path,
        options: &SearchOptions<'_>,
        fixed_strings: bool,
    ) -> Result<RgRun, CodeModeError> {
        let mut cmd = tokio::process::Command::new("rg");
        if options.files_only {
            cmd.arg("--files-with-matches");
        } else {
            cmd.arg("--json").arg("--no-heading");
        }
        cmd.arg("--color=never").arg("--max-filesize").arg("2M");
        if !options.case_sensitive {
            cmd.arg("--ignore-case");
        }
        if options.multiline {
            cmd.arg("--multiline");
        }
        if options.context_lines > 0 && !options.files_only {
            cmd.arg("--context").arg(options.context_lines.to_string());
        }
        if fixed_strings {
            cmd.arg("--fixed-strings");
        }
        if let Some(glob_pat) = options.glob {
            cmd.arg("--glob").arg(glob_pat);
        }
        cmd.arg("--")
            .arg(options.query)
            .arg(root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(RgRun::NotFound),
            Err(err) => {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.searchText".to_string(),
                    message: format!("failed to launch rg: {err}"),
                });
            }
        };

        let timeout = self.preset_timeout.min(Duration::from_secs(15));
        let output = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(CodeModeError::Cancelled),
            res = tokio::time::timeout(timeout, child.wait_with_output()) => match res {
                Ok(Ok(output)) => output,
                Ok(Err(err)) => {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.searchText".to_string(),
                        message: format!("rg execution failed: {err}"),
                    });
                }
                Err(_) => {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.searchText".to_string(),
                        message: "rg timed out".to_string(),
                    });
                }
            },
        };

        // Exit code 2 with a regex syntax error -> signal caller to retry with `--fixed-strings`.
        // Any other non-0/1 exit (e.g. an invalid glob on the fixed-strings retry) is a real
        // failure, reported explicitly instead of silently looking like "no matches".
        let exit = output.status.code();
        if exit == Some(2) && !fixed_strings {
            return Ok(RgRun::RegexError);
        }
        if !matches!(exit, Some(0) | Some(1)) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(CodeModeError::HostToolError {
                tool: "tools.searchText".to_string(),
                message: if detail.is_empty() {
                    format!("rg exited with status {}", output.status)
                } else {
                    format!("rg failed with status {}: {detail}", output.status)
                },
            });
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        if options.files_only {
            let mut files: Vec<String> = Vec::new();
            let mut truncated = false;
            for line in stdout.lines() {
                let path = Path::new(line);
                if line.is_empty() || self.policy.is_sensitive(path) {
                    continue;
                }
                let rel = path
                    .strip_prefix(&self.workspace)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .into_owned();
                if files.contains(&rel) {
                    continue;
                }
                if files.len() >= options.max_results {
                    truncated = true;
                    break;
                }
                files.push(rel);
            }
            files.sort();
            return Ok(RgRun::Files { files, truncated });
        }

        // Group JSON events per file so a hit can carry the context lines around it.
        let mut matches: Vec<(String, u64)> = Vec::new();
        let mut lines: BTreeMap<String, BTreeMap<u64, (String, bool)>> = BTreeMap::new();
        for line in stdout.lines() {
            // One extra match keeps the trailing context of the last reported hit complete.
            if matches.len() > options.max_results {
                break;
            }
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let kind = event.get("type").and_then(Value::as_str);
            let Some(data) = event.get("data") else {
                continue;
            };
            let Some(raw_path) = data
                .get("path")
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let path = Path::new(raw_path);
            if self.policy.is_sensitive(path) {
                continue;
            }
            let rel = path
                .strip_prefix(&self.workspace)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned();
            let Some(line_number) = data.get("line_number").and_then(Value::as_u64) else {
                continue;
            };
            let text = truncate_chars(
                data.get("lines")
                    .and_then(|l| l.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim_end_matches(['\r', '\n']),
                MAX_SEARCH_LINE_CHARS,
            );
            match kind {
                Some("match") => {
                    matches.push((rel.clone(), line_number));
                    lines
                        .entry(rel)
                        .or_default()
                        .insert(line_number, (text, true));
                }
                Some("context") => {
                    lines
                        .entry(rel)
                        .or_default()
                        .entry(line_number)
                        .or_insert((text, false));
                }
                _ => {}
            }
        }

        let mut hits = Vec::new();
        let mut bytes = 0usize;
        let mut truncated = false;
        for (path, line_number) in matches {
            if hits.len() >= options.max_results {
                truncated = true;
                break;
            }
            let Some(file_lines) = lines.get(&path) else {
                continue;
            };
            let (text, _) = file_lines.get(&line_number).cloned().unwrap_or_default();
            let mut hit = json!({
                "path": path,
                "line": line_number,
                "text": truncate_chars(&text, MAX_SEARCH_LINE_CHARS),
            });
            if options.context_lines > 0 {
                let context = |from: u64, to: u64| -> Vec<Value> {
                    (from..to)
                        .filter_map(|context_line| {
                            file_lines.get(&context_line).map(|(text, _)| {
                                json!({
                                    "line": context_line,
                                    "text": truncate_chars(text, MAX_SEARCH_LINE_CHARS),
                                })
                            })
                        })
                        .collect()
                };
                let before = context(
                    line_number.saturating_sub(options.context_lines as u64),
                    line_number,
                );
                let after = context(
                    line_number + 1,
                    line_number + 1 + options.context_lines as u64,
                );
                if !before.is_empty() {
                    hit["contextBefore"] = Value::Array(before);
                }
                if !after.is_empty() {
                    hit["contextAfter"] = Value::Array(after);
                }
            }
            bytes += hit.to_string().len();
            if bytes > MAX_SEARCH_OUTPUT_BYTES {
                truncated = true;
                break;
            }
            hits.push(hit);
        }
        Ok(RgRun::Hits { hits, truncated })
    }

    /// Rust walker used by `tools.searchText` when ripgrep is unavailable.
    async fn search_text_fallback(
        &self,
        root: &Path,
        options: &SearchOptions<'_>,
    ) -> Result<Value, CodeModeError> {
        const FALLBACK_MAX_FILES: usize = 20_000;
        let glob_matcher = options
            .glob
            .map(|pat| {
                let normalized = if pat.contains('/') {
                    pat.to_string()
                } else {
                    format!("**/{pat}")
                };
                globset::Glob::new(&normalized)
                    .or_else(|_| globset::Glob::new(pat))
                    .map(|g| g.compile_matcher())
            })
            .transpose()
            .map_err(|err| CodeModeError::HostToolError {
                tool: "tools.searchText".to_string(),
                message: format!("invalid glob pattern: {err}"),
            })?;
        let files = self
            .walk_files(root, FALLBACK_MAX_FILES)
            .await
            .map_err(|message| CodeModeError::HostToolError {
                tool: "tools.searchText".to_string(),
                message,
            })?;
        let query_lower = options.query.to_lowercase();
        let line_matches = |line: &str| {
            if options.case_sensitive {
                line.contains(options.query)
            } else {
                line.to_lowercase().contains(&query_lower)
            }
        };
        let context_items = |lines: &[&str], from: usize, to: usize| -> Vec<Value> {
            (from..to.min(lines.len()))
                .map(|index| {
                    json!({
                        "line": index + 1,
                        "text": truncate_chars(lines[index], MAX_SEARCH_LINE_CHARS),
                    })
                })
                .collect()
        };

        let mut hits: Vec<Value> = Vec::new();
        let mut matched_files: Vec<String> = Vec::new();
        let mut bytes = 0usize;
        let mut truncated = false;
        'files: for file in files {
            let rel = file.strip_prefix(&self.workspace).unwrap_or(&file);
            if let Some(matcher) = &glob_matcher
                && !matcher.is_match(rel)
                && !file.file_name().is_some_and(|name| matcher.is_match(name))
            {
                continue;
            }
            let Ok(text) = tokio::fs::read_to_string(&file).await else {
                continue;
            };
            let rel = rel.to_string_lossy().into_owned();
            if options.files_only {
                let found = if options.multiline {
                    if options.case_sensitive {
                        text.contains(options.query)
                    } else {
                        text.to_lowercase().contains(&query_lower)
                    }
                } else {
                    text.lines().any(line_matches)
                };
                if found {
                    if matched_files.len() >= options.max_results {
                        truncated = true;
                        break 'files;
                    }
                    matched_files.push(rel);
                }
                continue;
            }
            let lines: Vec<&str> = text.lines().collect();
            if options.multiline {
                // Match on a lowercased copy when case-insensitive, but keep every offset in
                // haystack coordinates: newlines survive lowercasing, so line numbers counted
                // on the haystack are exactly the original text's line numbers.
                let (haystack, needle) = if options.case_sensitive {
                    (text.clone(), options.query.to_string())
                } else {
                    (text.to_lowercase(), query_lower.clone())
                };
                let mut offset = 0usize;
                while !needle.is_empty()
                    && let Some(position) = haystack[offset..].find(&needle)
                {
                    let start = offset + position;
                    let end = (start + needle.len()).min(haystack.len());
                    let line_at = |offset: usize| {
                        haystack.as_bytes()[..offset.min(haystack.len())]
                            .iter()
                            .filter(|&&b| b == b'\n')
                            .count()
                            + 1
                    };
                    let start_line = line_at(start);
                    // The last matched byte decides the final line, so a match ending on a
                    // newline does not pull in the next line.
                    let end_line = line_at(end.saturating_sub(1).max(start)).max(start_line);
                    if hits.len() >= options.max_results {
                        truncated = true;
                        break 'files;
                    }
                    // Like ripgrep, report the complete lines the match spans rather than just
                    // the matched bytes, so both search paths return the same shape.
                    let hit_text = lines
                        .get(start_line.saturating_sub(1)..end_line)
                        .map(|slice| slice.join("\n"))
                        .unwrap_or_default();
                    let mut hit = json!({
                        "path": rel,
                        "line": start_line,
                        "text": truncate_chars(&hit_text, MAX_SEARCH_LINE_CHARS),
                    });
                    if options.context_lines > 0 {
                        let before = context_items(
                            &lines,
                            start_line.saturating_sub(options.context_lines + 1),
                            start_line.saturating_sub(1),
                        );
                        let after =
                            context_items(&lines, end_line, end_line + options.context_lines);
                        if !before.is_empty() {
                            hit["contextBefore"] = Value::Array(before);
                        }
                        if !after.is_empty() {
                            hit["contextAfter"] = Value::Array(after);
                        }
                    }
                    bytes += hit.to_string().len();
                    if bytes > MAX_SEARCH_OUTPUT_BYTES {
                        truncated = true;
                        break 'files;
                    }
                    hits.push(hit);
                    offset = end.max(start + 1);
                }
            } else {
                for (index, line) in lines.iter().enumerate() {
                    if !line_matches(line) {
                        continue;
                    }
                    if hits.len() >= options.max_results {
                        truncated = true;
                        break 'files;
                    }
                    let mut hit = json!({
                        "path": rel,
                        "line": index + 1,
                        "text": truncate_chars(line, MAX_SEARCH_LINE_CHARS),
                    });
                    if options.context_lines > 0 {
                        let before = context_items(
                            &lines,
                            index.saturating_sub(options.context_lines),
                            index,
                        );
                        let after =
                            context_items(&lines, index + 1, index + 1 + options.context_lines);
                        if !before.is_empty() {
                            hit["contextBefore"] = Value::Array(before);
                        }
                        if !after.is_empty() {
                            hit["contextAfter"] = Value::Array(after);
                        }
                    }
                    bytes += hit.to_string().len();
                    if bytes > MAX_SEARCH_OUTPUT_BYTES {
                        truncated = true;
                        break 'files;
                    }
                    hits.push(hit);
                }
            }
        }
        if options.files_only {
            Ok(search_files_value(matched_files, truncated))
        } else {
            Ok(search_hits_value(hits, truncated))
        }
    }

    /// Asks ripgrep for the `tools.findSymbols` candidate files: those containing the query.
    ///
    /// `rg -l -i -F --hidden` applies the same ignore rules and hidden-file visibility as
    /// the fallback walker, so only files that can define a matching symbol are ever opened
    /// here. Exit 1 (no matches) is an empty candidate list, not an error — unlike
    /// [`Self::run_rg`], a non-zero exit here must never masquerade as "no candidates" for
    /// other failures, so remaining non-zero exits stay errors. Returns `None` only when
    /// ripgrep is not installed, so the caller can prefilter with the Rust walker instead.
    async fn rg_candidate_files(
        &self,
        root: &Path,
        query: &str,
        glob: Option<&str>,
    ) -> Result<Option<Vec<PathBuf>>, CodeModeError> {
        let mut cmd = tokio::process::Command::new("rg");
        cmd.arg("-l")
            .arg("-i")
            .arg("-F")
            .arg("--hidden")
            .arg("--color=never")
            .arg("--max-filesize")
            .arg("2M");
        if let Some(glob_pat) = glob {
            cmd.arg("--glob").arg(glob_pat);
        }
        // `--hidden` descends into `.git/`; exclude it explicitly (the caller also drops any
        // path with a `.git` component, whatever the search root shape).
        cmd.arg("--glob").arg("!.git/**");
        cmd.arg("--")
            .arg(query)
            .arg(root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.findSymbols".to_string(),
                    message: format!("failed to launch rg: {err}"),
                });
            }
        };
        let timeout = self.preset_timeout.min(Duration::from_secs(15));
        let output = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(CodeModeError::Cancelled),
            res = tokio::time::timeout(timeout, child.wait_with_output()) => match res {
                Ok(Ok(output)) => output,
                Ok(Err(err)) => {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.findSymbols".to_string(),
                        message: format!("rg execution failed: {err}"),
                    });
                }
                Err(_) => {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.findSymbols".to_string(),
                        message: "rg timed out".to_string(),
                    });
                }
            },
        };
        match output.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter(|line| !line.is_empty())
                    .map(PathBuf::from)
                    .filter(|path| {
                        !path
                            .components()
                            .any(|component| component.as_os_str() == ".git")
                    })
                    .collect(),
            )),
            // No file contains the query: a valid empty answer, not a failure.
            Some(1) => Ok(Some(Vec::new())),
            _ => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(CodeModeError::HostToolError {
                    tool: "tools.findSymbols".to_string(),
                    message: format!(
                        "rg candidate search failed with status {}: {}",
                        output.status,
                        stderr.trim()
                    ),
                })
            }
        }
    }

    /// Fallback candidate prefilter for when ripgrep is unavailable: walk the tree, then read
    /// each outlineable file *without* the shared read cache and keep only files containing
    /// the query. Non-candidates therefore never enter (or evict from) the shared cache; the
    /// few candidates are parsed through [`Self::load_outline`] afterwards.
    async fn fallback_symbol_candidates(
        &self,
        root: &Path,
        query: &str,
        glob_matcher: &Option<globset::GlobMatcher>,
    ) -> Result<Vec<PathBuf>, CodeModeError> {
        use futures::StreamExt;
        use futures::future::BoxFuture;

        let files = self
            .walk_files(root, FIND_SYMBOLS_MAX_FILES)
            .await
            .map_err(|message| CodeModeError::HostToolError {
                tool: "tools.findSymbols".to_string(),
                message,
            })?;
        let host = self;
        let mut stream = futures::stream::iter(files.into_iter().map(|path| {
            let future: BoxFuture<'_, Option<PathBuf>> = Box::pin(async move {
                OutlineLanguage::from_path(&path)?;
                let relative = path.strip_prefix(&host.workspace).unwrap_or(&path);
                if let Some(matcher) = glob_matcher
                    && !matcher.is_match(relative)
                    && !path.file_name().is_some_and(|name| matcher.is_match(name))
                {
                    return None;
                }
                let metadata = tokio::fs::metadata(&path).await.ok()?;
                if metadata.len() > MAX_SYMBOL_FILE_BYTES {
                    return None;
                }
                // Direct read, deliberately bypassing the shared cache: most walked files
                // are not candidates and must not displace resident file text.
                let text = tokio::fs::read_to_string(&path).await.ok()?;
                contains_ignore_ascii_case(&text, query).then_some(path)
            });
            future
        }))
        .buffered(MAX_PARALLEL_FILE_READS);
        let mut candidates = Vec::new();
        while let Some(candidate) = stream.next().await {
            if let Some(path) = candidate {
                candidates.push(path);
            }
        }
        Ok(candidates)
    }

    /// Returns the parsed outline of `path`, serving repeats from the `(path, stamp)` outline
    /// cache in [`ReadCache`] and parsing through the shared file-text cache on a miss.
    ///
    /// `max_bytes` caps the file size considered (the `findSymbols` ceiling); `None` reads any
    /// size, as `getOutline` always did.
    async fn load_outline(
        &self,
        path: &Path,
        language: OutlineLanguage,
        max_bytes: Option<u64>,
    ) -> Result<Arc<Vec<OutlineSymbol>>, CodeModeError> {
        let metadata = tokio::fs::metadata(path).await.map_err(|source| {
            CodeModeError::Core(workbee_core::CoreError::Io {
                path: path.to_path_buf(),
                source,
            })
        })?;
        if max_bytes.is_some_and(|max| metadata.len() > max) {
            return Err(CodeModeError::HostToolError {
                tool: "tools.findSymbols".to_string(),
                message: format!(
                    "file '{}' exceeds the {} byte symbol-search ceiling",
                    path.display(),
                    max_bytes.unwrap_or_default()
                ),
            });
        }
        let stamp = FileStamp::from_metadata(&metadata);
        let key = FileKey::new(&self.workspace, path);
        if let Some(symbols) = self.cache.outline(&key, stamp) {
            return Ok(symbols);
        }
        let text = self.load_file_text(path).await?;
        let symbols = Arc::new(parse_outline(&text, language));
        self.cache.insert_outline(key, stamp, Arc::clone(&symbols));
        Ok(symbols)
    }

    /// Returns the resident whole-file text of `path`, reading it once on a cache miss.
    ///
    /// The whole file is cached once and sliced in memory, so a second line range of the same file
    /// never re-reads it. The stamp decides whether the resident text is still the file's text; a
    /// write drops the entry outright.
    async fn load_file_text(&self, path: &Path) -> Result<Arc<str>, CodeModeError> {
        let metadata = tokio::fs::metadata(path).await.map_err(|source| {
            CodeModeError::Core(workbee_core::CoreError::Io {
                path: path.to_path_buf(),
                source,
            })
        })?;
        let stamp = FileStamp::from_metadata(&metadata);
        let key = FileKey::new(&self.workspace, path);
        if let Some(text) = self.cache.file_text(&key, stamp) {
            self.meter.record_cache_hit();
            return Ok(text);
        }
        self.meter.record_cache_miss();
        let text: Arc<str> =
            Arc::from(tokio::fs::read_to_string(path).await.map_err(|source| {
                CodeModeError::Core(workbee_core::CoreError::Io {
                    path: path.to_path_buf(),
                    source,
                })
            })?);
        if !self.cache.insert_file(key, stamp, Arc::clone(&text)) {
            self.cache_rejections.fetch_add(1, Ordering::Relaxed);
        }
        Ok(text)
    }

    async fn write_file_atomic(&self, path: &Path, content: &str) -> Result<(), CodeModeError> {
        let temp = self.stage_file(path, content).await?;
        if let Err(source) = tokio::fs::rename(&temp, path).await {
            // Best-effort cleanup so a failed rename never leaves staging files behind.
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(CodeModeError::Core(workbee_core::CoreError::Io {
                path: path.to_path_buf(),
                source,
            }));
        }
        self.invalidate_path(path);
        Ok(())
    }

    /// Writes `content` to a unique staging file next to `path` and returns its location.
    ///
    /// The caller renames it into place, so a multi-file write can stage every file first and only
    /// then commit the renames.
    async fn stage_file(&self, path: &Path, content: &str) -> Result<PathBuf, CodeModeError> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|source| {
                CodeModeError::Core(workbee_core::CoreError::Io {
                    path: parent.to_path_buf(),
                    source,
                })
            })?;
        }
        // Unique temp suffix (pid + a process-wide sequence) so concurrent writes to the same
        // target never share a `.workbee-tmp` path and stomp each other's staging file.
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut temp_name = path.file_name().unwrap_or_default().to_os_string();
        temp_name.push(format!(".workbee-tmp-{}-{seq}", std::process::id()));
        let temp = path.with_file_name(temp_name);
        tokio::fs::write(&temp, content.as_bytes())
            .await
            .map_err(|source| {
                CodeModeError::Core(workbee_core::CoreError::Io {
                    path: temp.clone(),
                    source,
                })
            })?;
        Ok(temp)
    }

    /// Commits several staged writes as one unit.
    ///
    /// Every file is staged before the first rename. If a rename fails, renamed files are restored
    /// from their original contents (or removed when they were created) and the remaining staging
    /// files are deleted, so a multi-file patch never leaves a half-applied set behind.
    async fn commit_staged_writes(&self, staged: Vec<StagedWrite>) -> Result<(), CodeModeError> {
        let mut committed: Vec<StagedWrite> = Vec::new();
        for write in staged {
            if let Err(source) = tokio::fs::rename(&write.temp, &write.path).await {
                let _ = tokio::fs::remove_file(&write.temp).await;
                // Roll back everything already renamed so the patch is all-or-nothing.
                for done in committed.into_iter().rev() {
                    match done.original {
                        Some(text) => {
                            if let Ok(temp) = self.stage_file(&done.path, &text).await {
                                let _ = tokio::fs::rename(&temp, &done.path).await;
                            }
                        }
                        None => {
                            let _ = tokio::fs::remove_file(&done.path).await;
                        }
                    }
                    self.invalidate_path(&done.path);
                }
                return Err(CodeModeError::Core(workbee_core::CoreError::Io {
                    path: write.path,
                    source,
                }));
            }
            self.invalidate_path(&write.path);
            committed.push(write);
        }
        Ok(())
    }
}

/// One file write staged for [`BrokerHostTools::commit_staged_writes`].
struct StagedWrite {
    path: PathBuf,
    temp: PathBuf,
    /// Previous file text; `None` when the file did not exist.
    original: Option<String>,
}

/// One file of a multi-section `tools.applyPatch`, with its pre-image kept for rollback.
struct WorkingFile {
    /// Path as the patch named it, for the result and error messages.
    name: String,
    path: PathBuf,
    /// Text after every applied section.
    text: String,
    /// Pre-image; `None` when the file did not exist.
    original: Option<String>,
    /// Changed line ranges reported back to the model.
    ranges: Vec<ChangeRange>,
}

impl HostTools for BrokerHostTools {
    fn read_file(&self, req: ReadFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let path = self.policy.check_read(Path::new(&req.path))?;
            let Some(text) = self.load_optional_text(&path).await? else {
                return Ok(self.not_found_value(&req.path, &path));
            };
            let (content, start, end, total_lines) =
                slice_lines(&text, req.start_line, req.end_line);
            let mut value = json!({
                "path": req.path,
                "startLine": start,
                "endLine": end,
                "totalLines": total_lines,
                "content": content,
            });
            let decision = self.exploration_check(
                &format!("readFile:{}", req.path),
                explored_range(start, end, total_lines),
            );
            apply_exploration_decision(&mut value, decision, "tools.readFile")?;
            Ok(value)
        })
    }

    fn read_files(&self, req: ReadFilesRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            // Validate every path up front so one denied read fails the batch before any I/O.
            let mut planned: Vec<(ReadFileRequest, PathBuf)> =
                Vec::with_capacity(req.requests.len());
            for range in req.requests {
                let path = self.policy.check_read(Path::new(&range.path))?;
                planned.push((range, path));
            }
            // Load each distinct file once, concurrently (bounded): several ranges of one file
            // cost one cache lookup and at most one disk read, and distinct files read in
            // parallel. A missing file is reported per range instead of failing the batch.
            let mut order: Vec<PathBuf> = Vec::new();
            for (_, path) in &planned {
                if !order.contains(path) {
                    order.push(path.clone());
                }
            }
            let loaded = self.load_texts_bounded(&order).await?;
            let texts: BTreeMap<&Path, Option<Arc<str>>> =
                order.iter().map(PathBuf::as_path).zip(loaded).collect();

            let mut reads = Vec::with_capacity(planned.len());
            let mut decision = NoOpDecision::Allow;
            for (range, path) in &planned {
                let text = texts
                    .get(path.as_path())
                    .expect("every planned path was loaded");
                let Some(text) = text else {
                    reads.push(self.not_found_value(&range.path, path));
                    continue;
                };
                let (content, start, end, total_lines) =
                    slice_lines(text, range.start_line, range.end_line);
                reads.push(json!({
                    "path": range.path,
                    "startLine": start,
                    "endLine": end,
                    "totalLines": total_lines,
                    "content": content,
                }));
                // Every range of the batch loaded, so this call really explored them.
                decision = combine_exploration(
                    decision,
                    self.exploration_check(
                        &format!("readFile:{}", range.path),
                        explored_range(start, end, total_lines),
                    ),
                );
            }
            let total = reads.len();
            let mut value = json!({ "reads": reads, "total": total });
            apply_exploration_decision(&mut value, decision, "tools.readFiles")?;
            Ok(value)
        })
    }

    fn search_text(&self, req: SearchTextRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let args = serde_json::to_value(&req).map_err(|err| CodeModeError::HostToolError {
                tool: "tools.searchText".to_string(),
                message: err.to_string(),
            })?;
            let key = self
                .cache_key("searchText", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(mut value) = self.cached(&key) {
                let decision = self.exploration_check(
                    &format!(
                        "searchText:{}|{}|{}",
                        req.query,
                        req.path.as_deref().unwrap_or(""),
                        req.glob.as_deref().unwrap_or("")
                    ),
                    None,
                );
                apply_exploration_decision(&mut value, decision, "tools.searchText")?;
                return Ok(value);
            }
            if req.query.is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.searchText".to_string(),
                    message: "query must not be empty".to_string(),
                });
            }
            let root = req
                .path
                .as_deref()
                .map(|path| self.policy.check_read(Path::new(path)))
                .transpose()?
                .unwrap_or_else(|| self.workspace.clone());
            // The path passed the policy check, so a missing target is answered as notFound with
            // suggestions instead of surfacing ripgrep's exit 2.
            if let Some(requested) = req.path.as_deref()
                && tokio::fs::symlink_metadata(&root)
                    .await
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(self.search_not_found_value(requested, &root, req.files_only));
            }
            let options = SearchOptions {
                query: &req.query,
                glob: req.glob.as_deref(),
                max_results: req.max_results.unwrap_or(50).min(200),
                context_lines: req.context_lines.unwrap_or(0).min(MAX_SEARCH_CONTEXT_LINES),
                files_only: req.files_only,
                case_sensitive: req.case_sensitive,
                multiline: req.multiline,
            };

            // Prefer ripgrep (`rg --json`) for speed, regex support, and `.gitignore` respect.
            // Retry with `--fixed-strings` when the query is not a valid regex, and fall back to
            // a full-repo Rust walker if `rg` is unavailable.
            let value = match self.run_rg(&root, &options, false).await? {
                RgRun::RegexError => self.run_rg(&root, &options, true).await?.into_value(),
                other => other.into_value(),
            };
            let mut value = match value {
                Some(value) => value,
                None => self.search_text_fallback(&root, &options).await?,
            };
            self.remember(key, &value);
            let decision = self.exploration_check(
                &format!(
                    "searchText:{}|{}|{}",
                    req.query,
                    req.path.as_deref().unwrap_or(""),
                    req.glob.as_deref().unwrap_or("")
                ),
                None,
            );
            apply_exploration_decision(&mut value, decision, "tools.searchText")?;
            Ok(value)
        })
    }

    fn get_outline(&self, req: GetOutlineRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let args = serde_json::to_value(&req).map_err(|err| CodeModeError::HostToolError {
                tool: "tools.getOutline".to_string(),
                message: err.to_string(),
            })?;
            let key = self
                .cache_key("getOutline", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(value) = self.cached(&key) {
                return Ok(value);
            }
            let path = self.policy.check_read(Path::new(&req.path))?;
            let language =
                OutlineLanguage::from_path(&path).ok_or_else(|| CodeModeError::HostToolError {
                    tool: "tools.getOutline".to_string(),
                    message: format!(
                        "unsupported file type '{}'; supported: Rust, TypeScript, JavaScript, \
                         Python, Go, Swift, Java, Kotlin, C/C++, C#",
                        req.path
                    ),
                })?;
            // Outlines come from the `(path, stamp)` outline cache, backed by the shared
            // whole-file read cache on a miss, so re-outlining (or a later `findSymbols` over
            // the same file) never re-reads or re-parses unchanged text.
            let outline = self.load_outline(&path, language, None).await?;
            let total = outline.len();
            let truncated = total > MAX_OUTLINE_SYMBOLS;
            let symbols: Vec<OutlineSymbol> =
                outline.iter().take(MAX_OUTLINE_SYMBOLS).cloned().collect();
            let mut value = json!({
                "path": req.path,
                "language": language.as_str(),
                "symbols": symbols,
                "total": total,
            });
            if truncated {
                value["truncated"] = Value::Bool(true);
            }
            self.remember(key, &value);
            Ok(value)
        })
    }

    fn find_symbols(&self, req: FindSymbolsRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let query = req.query.trim().to_string();
            if query.is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.findSymbols".to_string(),
                    message: "query must not be empty".to_string(),
                });
            }
            let args = serde_json::to_value(&req).map_err(|err| CodeModeError::HostToolError {
                tool: "tools.findSymbols".to_string(),
                message: err.to_string(),
            })?;
            let key = self
                .cache_key("findSymbols", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(value) = self.cached(&key) {
                return Ok(value);
            }
            let root = req
                .path
                .as_deref()
                .map(|path| self.policy.check_read(Path::new(path)))
                .transpose()?
                .unwrap_or_else(|| self.workspace.clone());
            if let Some(requested) = req.path.as_deref()
                && tokio::fs::symlink_metadata(&root)
                    .await
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(self.not_found_value(requested, &root));
            }
            let glob_matcher = req
                .glob
                .as_deref()
                .map(|pat| {
                    let trimmed = pat.trim();
                    let normalized = if trimmed.contains('/') {
                        trimmed.to_string()
                    } else {
                        format!("**/{trimmed}")
                    };
                    globset::Glob::new(&normalized)
                        .or_else(|_| globset::Glob::new(trimmed))
                        .map(|g| g.compile_matcher())
                })
                .transpose()
                .map_err(|err| CodeModeError::HostToolError {
                    tool: "tools.findSymbols".to_string(),
                    message: format!("invalid glob pattern: {err}"),
                })?;
            let kind_filter = req
                .kind
                .as_deref()
                .map(str::trim)
                .filter(|kind| !kind.is_empty())
                .map(str::to_ascii_lowercase);
            let query_lower = query.to_ascii_lowercase();

            // Candidate files first: ripgrep's `rg -l -i -F` names only files containing the
            // query (exit 1 = none), and the no-ripgrep fallback prefilters by reading files
            // outside the shared cache. Either way, outlines are parsed for candidates only,
            // so a search for one symbol never floods the read cache with the whole tree.
            let mut truncated = false;
            let candidates = match self
                .rg_candidate_files(&root, &query, req.glob.as_deref())
                .await?
            {
                Some(files) => files,
                None => {
                    self.fallback_symbol_candidates(&root, &query, &glob_matcher)
                        .await?
                }
            };
            // Keep the parse set bounded and deterministic, whatever order `rg` printed.
            let mut targets: Vec<(PathBuf, OutlineLanguage)> = candidates
                .into_iter()
                .filter(|path| !self.policy.is_sensitive(path))
                .filter(|path| {
                    !path
                        .components()
                        .any(|component| component.as_os_str() == ".git")
                })
                .filter_map(|path| OutlineLanguage::from_path(&path).map(|lang| (path, lang)))
                .collect();
            targets.sort_by(|a, b| a.0.cmp(&b.0));
            targets.dedup();
            if targets.len() > FIND_SYMBOLS_MAX_FILES {
                truncated = true;
                targets.truncate(FIND_SYMBOLS_MAX_FILES);
            }

            // Parse candidate outlines with bounded parallelism, preserving candidate order.
            // A file that vanished or outgrew the size ceiling since the prefilter is skipped,
            // exactly as the old sequential loop skipped unreadable files.
            use futures::StreamExt;
            use futures::future::BoxFuture;

            let host = self;
            let mut stream = futures::stream::iter(targets.into_iter().map(|(path, language)| {
                let future: BoxFuture<'_, Option<(PathBuf, Arc<Vec<OutlineSymbol>>)>> =
                    Box::pin(async move {
                        host.load_outline(&path, language, Some(MAX_SYMBOL_FILE_BYTES))
                            .await
                            .ok()
                            .map(|symbols| (path, symbols))
                    });
                future
            }))
            .buffered(MAX_PARALLEL_FILE_READS);

            let mut found: Vec<(u8, String, OutlineSymbol)> = Vec::new();
            let mut scanned = 0usize;
            'candidates: while let Some(loaded) = stream.next().await {
                // A candidate that vanished, outgrew the ceiling or is not UTF-8 is skipped;
                // it must not end the scan for the candidates after it.
                let Some((path, symbols)) = loaded else {
                    continue;
                };
                scanned += 1;
                let rel = path
                    .strip_prefix(&self.workspace)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned();
                for symbol in symbols.iter() {
                    if !symbol.name.to_ascii_lowercase().contains(&query_lower) {
                        continue;
                    }
                    if let Some(kind) = &kind_filter
                        && symbol.kind.to_ascii_lowercase() != *kind
                    {
                        continue;
                    }
                    found.push((
                        symbol_rank(&symbol.name, &query, &query_lower),
                        rel.clone(),
                        symbol.clone(),
                    ));
                    if found.len() >= FIND_SYMBOLS_MAX_MATCHES {
                        truncated = true;
                        break 'candidates;
                    }
                }
            }

            found.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.line.cmp(&b.2.line))
                    .then_with(|| a.2.name.cmp(&b.2.name))
            });
            let total = found.len();
            if total > FIND_SYMBOLS_MAX_RESULTS {
                truncated = true;
            }
            let symbols: Vec<Value> = found
                .into_iter()
                .take(FIND_SYMBOLS_MAX_RESULTS)
                .map(|(_, path, symbol)| {
                    let mut value = json!({
                        "path": path,
                        "name": symbol.name,
                        "kind": symbol.kind,
                        "line": symbol.line,
                        "endLine": symbol.end_line,
                    });
                    if let Some(container) = symbol.container {
                        value["container"] = Value::String(container);
                    }
                    value
                })
                .collect();
            let mut value = json!({
                "symbols": symbols,
                "total": total,
                "scannedFiles": scanned,
            });
            if truncated {
                value["truncated"] = Value::Bool(true);
            }
            self.remember(key, &value);
            Ok(value)
        })
    }

    fn list_files(&self, req: ListFilesRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let args = serde_json::to_value(&req).map_err(|err| CodeModeError::HostToolError {
                tool: "tools.listFiles".to_string(),
                message: err.to_string(),
            })?;
            let key = self
                .cache_key("listFiles", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(mut value) = self.cached(&key) {
                let decision = self.exploration_check(
                    &format!(
                        "listFiles:{}|{}|{}",
                        req.path.as_deref().unwrap_or(""),
                        req.glob.as_deref().unwrap_or(""),
                        req.include_ignored
                    ),
                    None,
                );
                apply_exploration_decision(&mut value, decision, "tools.listFiles")?;
                return Ok(value);
            }
            let root = req
                .path
                .as_deref()
                .map(|path| self.policy.check_read(Path::new(path)))
                .transpose()?
                .unwrap_or_else(|| self.workspace.clone());
            if let Some(requested) = req.path.as_deref()
                && tokio::fs::symlink_metadata(&root)
                    .await
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(self.not_found_value(requested, &root));
            }
            let max_results = req.max_results.unwrap_or(200).min(1000);
            let glob_matcher = req
                .glob
                .as_deref()
                .map(|pat| {
                    let trimmed = pat.trim();
                    let normalized = if trimmed.contains('/') {
                        trimmed.to_string()
                    } else {
                        format!("**/{trimmed}")
                    };
                    globset::Glob::new(&normalized)
                        .or_else(|_| globset::Glob::new(trimmed))
                        .map(|g| g.compile_matcher())
                })
                .transpose()
                .map_err(|err| CodeModeError::HostToolError {
                    tool: "tools.listFiles".to_string(),
                    message: format!("invalid glob pattern: {err}"),
                })?;
            // Walk more files when a glob filter is active so matching entries deeper in the tree
            // are not hidden by the unfiltered walk cap.
            let walk_cap = if glob_matcher.is_some() {
                (max_results.saturating_mul(20)).min(20_000)
            } else {
                max_results
            };
            let files = self
                .walk_files_with(&root, walk_cap, req.include_ignored)
                .await
                .map_err(|message| CodeModeError::HostToolError {
                    tool: "tools.listFiles".to_string(),
                    message,
                })?;
            let names: Vec<String> = files
                .iter()
                .filter_map(|path| {
                    let rel = path.strip_prefix(&self.workspace).unwrap_or(path);
                    if let Some(matcher) = &glob_matcher
                        && !matcher.is_match(rel)
                        && !path.file_name().is_some_and(|name| matcher.is_match(name))
                    {
                        return None;
                    }
                    Some(rel.to_string_lossy().into_owned())
                })
                .take(max_results)
                .collect();
            let mut value = json!({ "files": names, "total": names.len() });
            self.remember(key, &value);
            let decision = self.exploration_check(
                &format!(
                    "listFiles:{}|{}|{}",
                    req.path.as_deref().unwrap_or(""),
                    req.glob.as_deref().unwrap_or(""),
                    req.include_ignored
                ),
                None,
            );
            apply_exploration_decision(&mut value, decision, "tools.listFiles")?;
            Ok(value)
        })
    }

    fn read_skill(&self, req: ReadSkillRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let name = req.name.trim();
            if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
                return Err(CodeModeError::PolicyDenied {
                    tool: "tools.readSkill".to_string(),
                    reason: "invalid skill name".to_string(),
                });
            }
            for dir in &self.skill_dirs {
                let expanded = workbee_core::expand_tilde(dir, self.home_dir.as_deref());
                let base = if expanded.is_absolute() {
                    expanded
                } else {
                    self.workspace.join(expanded)
                };
                for candidate in [
                    base.join(name).join("SKILL.md"),
                    base.join(format!("{name}.md")),
                ] {
                    if candidate.is_file() {
                        let content =
                            tokio::fs::read_to_string(&candidate)
                                .await
                                .map_err(|source| {
                                    CodeModeError::Core(workbee_core::CoreError::Io {
                                        path: candidate.clone(),
                                        source,
                                    })
                                })?;
                        return Ok(json!({
                            "name": name,
                            "path": candidate.to_string_lossy(),
                            "content": content,
                        }));
                    }
                }
            }
            Err(CodeModeError::HostToolError {
                tool: "tools.readSkill".to_string(),
                message: format!("skill '{name}' not found in configured skill_dirs"),
            })
        })
    }

    fn read_spill(&self, req: ReadSpillRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let id = req.id.trim();
            if id.is_empty()
                || id.contains('/')
                || id.contains('\\')
                || id.contains("..")
                || id.contains('\0')
            {
                return Err(CodeModeError::PolicyDenied {
                    tool: "tools.readSpill".to_string(),
                    reason: format!("invalid spill id '{}'", req.id),
                });
            }
            let candidate = self.spills_dir.join(id);
            let canonical_root = tokio::fs::canonicalize(&self.spills_dir)
                .await
                .map_err(|_| CodeModeError::HostToolError {
                    tool: "tools.readSpill".to_string(),
                    message: format!("spill '{id}' not found"),
                })?;
            let canonical_file = tokio::fs::canonicalize(&candidate).await.map_err(|_| {
                CodeModeError::HostToolError {
                    tool: "tools.readSpill".to_string(),
                    message: format!("spill '{id}' not found"),
                }
            })?;
            if !canonical_file.starts_with(&canonical_root) {
                return Err(CodeModeError::PolicyDenied {
                    tool: "tools.readSpill".to_string(),
                    reason: "spill path escaped session spill directory".to_string(),
                });
            }
            let text = tokio::fs::read_to_string(&canonical_file)
                .await
                .map_err(|source| {
                    CodeModeError::Core(workbee_core::CoreError::Io {
                        path: canonical_file.clone(),
                        source,
                    })
                })?;
            let max_spill_read_lines = self.spill_read_max_lines.max(1);
            let lines: Vec<&str> = text.lines().collect();
            let total_lines = lines.len();
            // Tail mode: the last lines, clamped to the per-read line budget; an empty spill
            // reports `endLine: 0` exactly like the line-range mode below.
            if let Some(tail_lines) = req.tail_lines {
                let count = tail_lines.min(max_spill_read_lines).min(total_lines);
                let start = total_lines + 1 - count;
                let end = total_lines;
                let mut value = json!({
                    "id": id,
                    "startLine": if count == 0 { 1 } else { start },
                    "endLine": end,
                    "totalLines": total_lines,
                    "content": lines[total_lines - count..].join("\n"),
                });
                let decision = self.exploration_check(
                    &format!("readSpill:{id}:tail:{count}"),
                    explored_range(start, end, total_lines),
                );
                apply_exploration_decision(&mut value, decision, "tools.readSpill")?;
                return Ok(value);
            }
            // Search mode: literal substring by default (case-insensitive unless requested),
            // or a bounded regex when `regex: true`; an optional start/end range restricts it.
            if let Some(raw_query) = req.query.as_deref() {
                let query = raw_query.trim();
                let context_lines = req
                    .context_lines
                    .unwrap_or(DEFAULT_SPILL_SEARCH_CONTEXT)
                    .min(MAX_SEARCH_CONTEXT_LINES);
                let max_results = req
                    .max_results
                    .unwrap_or(DEFAULT_SPILL_SEARCH_RESULTS)
                    .clamp(1, MAX_SPILL_SEARCH_RESULTS);
                let range_start = req.start_line.unwrap_or(1).max(1);
                let range_end = req.end_line.unwrap_or(usize::MAX).max(range_start);
                let regex = if req.regex {
                    Some(
                        regex::RegexBuilder::new(query)
                            .case_insensitive(!req.case_sensitive)
                            .size_limit(MAX_SPILL_REGEX_BYTES)
                            .build()
                            .map_err(|err| CodeModeError::HostToolError {
                                tool: "tools.readSpill".to_string(),
                                message: format!("invalid regex query: {err}"),
                            })?,
                    )
                } else {
                    None
                };
                let needle = query.to_lowercase();
                let mut hits: Vec<Value> = Vec::new();
                let mut bytes = 0usize;
                let mut truncated = false;
                for (index, line) in lines.iter().enumerate() {
                    let line_number = index + 1;
                    if line_number < range_start || line_number > range_end {
                        continue;
                    }
                    let matched = match &regex {
                        Some(pattern) => pattern.is_match(line),
                        None if req.case_sensitive => line.contains(query),
                        None => line.to_lowercase().contains(&needle),
                    };
                    if !matched {
                        continue;
                    }
                    if hits.len() >= max_results {
                        truncated = true;
                        break;
                    }
                    let mut hit = json!({
                        "line": line_number,
                        "text": truncate_chars(line, MAX_SEARCH_LINE_CHARS),
                    });
                    if context_lines > 0 {
                        let context = |from: usize, to: usize| -> Vec<Value> {
                            (from..to)
                                .filter_map(|num| {
                                    lines.get(num - 1).map(|text| {
                                        json!({
                                            "line": num,
                                            "text": truncate_chars(text, MAX_SEARCH_LINE_CHARS),
                                        })
                                    })
                                })
                                .collect()
                        };
                        let before = context(
                            line_number.saturating_sub(context_lines).max(1),
                            line_number,
                        );
                        let after = context(
                            line_number + 1,
                            (line_number + 1 + context_lines).min(total_lines + 1),
                        );
                        if !before.is_empty() {
                            hit["contextBefore"] = Value::Array(before);
                        }
                        if !after.is_empty() {
                            hit["contextAfter"] = Value::Array(after);
                        }
                    }
                    bytes += hit.to_string().len();
                    if bytes > MAX_SEARCH_OUTPUT_BYTES {
                        truncated = true;
                        break;
                    }
                    hits.push(hit);
                }
                let total = hits.len();
                let mut value = json!({
                    "id": id,
                    "query": query,
                    "totalLines": total_lines,
                    "hits": hits,
                    "total": total,
                    "truncated": truncated,
                });
                let decision = self.exploration_check(
                    &format!(
                        "readSpill:{id}:q:{query}:{}:{}",
                        if req.case_sensitive {
                            "case"
                        } else {
                            "insensitive"
                        },
                        if req.regex { "regex" } else { "literal" }
                    ),
                    explored_range(range_start, range_end, total_lines),
                );
                apply_exploration_decision(&mut value, decision, "tools.readSpill")?;
                return Ok(value);
            }
            let start = req.start_line.unwrap_or(1).max(1);
            let requested_end = req
                .end_line
                .unwrap_or_else(|| start.saturating_add(max_spill_read_lines - 1))
                .max(start);
            // Clamp to what actually exists: an empty spill reports `endLine: 0`, and a start
            // past the last line reports `endLine: total_lines` with empty content, rather than
            // claiming a line beyond the file.
            let end = if total_lines == 0 {
                0
            } else if start > total_lines {
                total_lines
            } else {
                requested_end
                    .min(start.saturating_add(max_spill_read_lines - 1))
                    .min(total_lines)
            };
            let selected: Vec<&str> = lines
                .iter()
                .enumerate()
                .filter(|(index, _)| index + 1 >= start && *index < end)
                .map(|(_, line)| *line)
                .collect();
            let mut value = json!({
                "id": id,
                "startLine": start,
                "endLine": end,
                "totalLines": total_lines,
                "content": selected.join("\n"),
            });
            let decision = self.exploration_check(
                &format!("readSpill:{id}"),
                explored_range(start, end, total_lines),
            );
            apply_exploration_decision(&mut value, decision, "tools.readSpill")?;
            Ok(value)
        })
    }

    fn git_status(&self) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let tool = "tools.gitStatus";
            let args = Value::Object(serde_json::Map::new());
            let key = self
                .cache_key("gitStatus", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(mut value) = self.cached(&key) {
                let decision = self.exploration_check("gitStatus", None);
                apply_exploration_decision(&mut value, decision, tool)?;
                return Ok(value);
            }

            let output = self
                .run_git_readonly(
                    tool,
                    &[
                        "status",
                        "--porcelain=v1",
                        "-z",
                        "--branch",
                        "--untracked-files=normal",
                    ],
                )
                .await?;
            if output.truncated {
                return Err(CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message: "git status output is too large to inspect safely".to_string(),
                });
            }
            let raw = require_utf8(tool, &output.stdout)?;
            let report =
                parse_git_status_z(raw).map_err(|message| CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message,
                })?;

            let mut entries = Vec::new();
            let mut filtered_sensitive = 0usize;
            for entry in report.entries {
                if self.policy.is_sensitive(Path::new(&entry.path))
                    || entry
                        .orig_path
                        .as_deref()
                        .is_some_and(|orig| self.policy.is_sensitive(Path::new(orig)))
                {
                    filtered_sensitive += 1;
                    continue;
                }
                let mut value = json!({ "status": entry.status, "path": entry.path });
                if let Some(orig) = entry.orig_path {
                    value["origPath"] = Value::String(orig);
                }
                entries.push(value);
            }
            let total = entries.len();
            let mut value = json!({
                "branch": report.branch,
                "upstream": report.upstream,
                "ahead": report.ahead,
                "behind": report.behind,
                "entries": entries,
                "total": total,
                "filteredSensitive": filtered_sensitive,
            });
            self.remember(key, &value);
            let decision = self.exploration_check("gitStatus", None);
            apply_exploration_decision(&mut value, decision, tool)?;
            Ok(value)
        })
    }

    fn git_diff(&self, req: GitDiffRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let tool = "tools.gitDiff";
            let path = req
                .path
                .as_deref()
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_string);
            if let Some(path) = path.as_deref() {
                self.policy.check_read(Path::new(path))?;
            }
            let base = req
                .base
                .as_deref()
                .map(str::trim)
                .filter(|base| !base.is_empty())
                .map(str::to_string);
            if let Some(base) = base.as_deref() {
                validate_git_revision(base).map_err(|message| CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message,
                })?;
            }
            let args = json!({ "path": path, "staged": req.staged, "base": base });
            let key = self
                .cache_key("gitDiff", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(mut value) = self.cached(&key) {
                let decision =
                    self.exploration_check(&git_diff_target(&path, req.staged, &base), None);
                apply_exploration_decision(&mut value, decision, tool)?;
                return Ok(value);
            }

            // Read-only revision arguments; `--` keeps a path that looks like an option from
            // being parsed as one.
            let mut diff_args: Vec<String> = vec![
                "diff".to_string(),
                "--no-color".to_string(),
                "--no-ext-diff".to_string(),
                "--no-textconv".to_string(),
            ];
            if req.staged {
                diff_args.push("--cached".to_string());
            }
            if let Some(base) = &base {
                diff_args.push(base.clone());
            }
            diff_args.push("--".to_string());
            if let Some(path) = &path {
                diff_args.push(path.clone());
            }
            let diff_refs: Vec<&str> = diff_args.iter().map(String::as_str).collect();
            let diff = self.run_git_readonly(tool, &diff_refs).await?;
            // Sections are filtered by their own header paths (both sides, so a rename or copy
            // out of a sensitive path disappears entirely) instead of trusting a name listing.
            let rendered = String::from_utf8_lossy(&diff.stdout);
            let (kept, filtered_sensitive, files) = filter_diff_sections(&rendered, |entry| {
                self.policy.is_sensitive(Path::new(entry))
            });
            let (diff_text, display_truncated) = bounded_text(&kept, GIT_TOOL_MAX_DIFF_BYTES);

            let total = files.len();
            let mut value = json!({
                "path": path,
                "staged": req.staged,
                "base": base,
                "files": files,
                "total": total,
                "filteredSensitive": filtered_sensitive,
                "diff": diff_text,
                "truncated": diff.truncated || display_truncated,
            });
            self.remember(key, &value);
            let decision = self.exploration_check(&git_diff_target(&path, req.staged, &base), None);
            apply_exploration_decision(&mut value, decision, tool)?;
            Ok(value)
        })
    }

    fn git_log(&self, req: GitLogRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let tool = "tools.gitLog";
            let path = req
                .path
                .as_deref()
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_string);
            if let Some(path) = path.as_deref() {
                self.policy.check_read(Path::new(path))?;
            }
            let limit = req
                .limit
                .unwrap_or(GIT_LOG_DEFAULT_LIMIT)
                .clamp(1, GIT_LOG_MAX_LIMIT);
            let args = json!({ "limit": limit, "path": path });
            let key = self
                .cache_key("gitLog", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(mut value) = self.cached(&key) {
                let decision = self.exploration_check(&git_log_target(limit, &path), None);
                apply_exploration_decision(&mut value, decision, tool)?;
                return Ok(value);
            }

            // One extra commit detects truncation without a second invocation.
            let max_count = format!("-n{}", limit.saturating_add(1));
            let mut log_args: Vec<String> = vec![
                "log".to_string(),
                "-z".to_string(),
                "--no-color".to_string(),
                "--no-show-signature".to_string(),
                format!("--format={GIT_LOG_FORMAT}"),
                max_count,
            ];
            if let Some(path) = &path {
                log_args.push("--".to_string());
                log_args.push(path.clone());
            }
            let log_refs: Vec<&str> = log_args.iter().map(String::as_str).collect();
            let output = self.run_git_readonly(tool, &log_refs).await?;
            if output.truncated {
                return Err(CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message: "git log output is too large to inspect safely".to_string(),
                });
            }
            let raw = require_utf8(tool, &output.stdout)?;
            let mut commits =
                parse_git_log_z(raw).map_err(|message| CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message,
                })?;
            let truncated = commits.len() > limit;
            commits.truncate(limit);

            let total = commits.len();
            let mut value = json!({
                "commits": commits,
                "total": total,
                "limit": limit,
                "path": path,
                "truncated": truncated,
            });
            self.remember(key, &value);
            let decision = self.exploration_check(&git_log_target(limit, &path), None);
            apply_exploration_decision(&mut value, decision, tool)?;
            Ok(value)
        })
    }

    fn git_show(&self, req: GitShowRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let tool = "tools.gitShow";
            let rev = req.rev.trim().to_string();
            validate_git_commit_rev(&rev).map_err(|message| CodeModeError::HostToolError {
                tool: tool.to_string(),
                message,
            })?;
            // Historical reads are pinned to the workspace itself: a path that only passes
            // because of an extra read root names a tree this repository does not have.
            let (path, rel_path) = match req.path.as_deref() {
                Some(raw_path) => {
                    let resolved = self.policy.check_read(Path::new(raw_path))?;
                    let relative = resolved.strip_prefix(&self.workspace).map_err(|_| {
                        CodeModeError::PolicyDenied {
                            tool: tool.to_string(),
                            reason: format!("path {raw_path:?} is outside the workspace; gitShow historical reads require a workspace path"),
                        }
                    })?;
                    let rel_path = relative
                        .components()
                        .map(|component| component.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/");
                    (Some(raw_path.to_string()), rel_path)
                }
                None => {
                    if req.start_line.is_some() || req.end_line.is_some() {
                        return Err(CodeModeError::HostToolError {
                            tool: tool.to_string(),
                            message:
                                "startLine and endLine require path (commit mode has no line range)"
                                    .to_string(),
                        });
                    }
                    (None, String::new())
                }
            };
            let args = json!({
                "rev": rev,
                "path": path,
                "startLine": req.start_line,
                "endLine": req.end_line,
            });
            let key = self
                .cache_key("gitShow", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(mut value) = self.cached(&key) {
                let mode = path.as_ref().map_or("commit", |_| "file");
                let commit_sha = value
                    .get("commitSha")
                    .or_else(|| value.get("hash"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let decision = self.exploration_check(
                    &git_show_target(mode, &commit_sha, &path),
                    path.as_ref()
                        .map(|_| (req.start_line.unwrap_or(1), req.end_line.unwrap_or(1))),
                );
                apply_exploration_decision(&mut value, decision, tool)?;
                return Ok(value);
            }

            let commit_sha = resolve_commit_sha(self, tool, &rev).await?;
            let mut value = if path.is_none() {
                // Commit mode: metadata from one git show invocation, diff from another so
                // the message body never contaminates the patch text.
                let meta_args: Vec<String> = vec![
                    "show".to_string(),
                    "--no-color".to_string(),
                    "--format=%H%x1f%h%x1f%an%x1f%aI%x1f%s%x1f%b%x1e".to_string(),
                    "--no-patch".to_string(),
                    commit_sha.clone(),
                ];
                let meta_refs: Vec<&str> = meta_args.iter().map(String::as_str).collect();
                let meta_output = self.run_git_readonly(tool, &meta_refs).await?;
                if meta_output.truncated {
                    return Err(CodeModeError::HostToolError {
                        tool: tool.to_string(),
                        message: "git show metadata is too large to inspect safely".to_string(),
                    });
                }
                let meta_raw = require_utf8(tool, &meta_output.stdout)?;
                let record = meta_raw.trim_end_matches(['\0', '\n']);
                let mut fields = record.split('\x1f');
                let (hash, short, author, date, subject, body) = (
                    fields.next().unwrap_or_default(),
                    fields.next().unwrap_or_default(),
                    fields.next().unwrap_or_default(),
                    fields.next().unwrap_or_default(),
                    fields.next().unwrap_or_default(),
                    fields.collect::<Vec<_>>().join("\x1f"),
                );
                if hash != commit_sha {
                    return Err(CodeModeError::HostToolError {
                        tool: tool.to_string(),
                        message: "git show metadata does not match the resolved commit".to_string(),
                    });
                }
                let (body, _body_truncated) = bounded_text(&body, GIT_SHOW_MAX_BODY_BYTES);

                let diff_args: Vec<String> = vec![
                    "show".to_string(),
                    "--no-color".to_string(),
                    "--no-ext-diff".to_string(),
                    "--no-textconv".to_string(),
                    "--no-show-signature".to_string(),
                    "--format=".to_string(),
                    "-p".to_string(),
                    commit_sha.clone(),
                ];
                let diff_refs: Vec<&str> = diff_args.iter().map(String::as_str).collect();
                let diff_output = self.run_git_readonly(tool, &diff_refs).await?;
                // Sections are filtered by their own header paths (both sides) so a sensitive
                // file that only existed historically still disappears whole.
                let rendered = String::from_utf8_lossy(&diff_output.stdout);
                let (kept, filtered_sensitive, files) = filter_diff_sections(&rendered, |entry| {
                    self.policy.is_sensitive(Path::new(entry))
                });
                let (diff_text, display_truncated) = bounded_text(&kept, GIT_TOOL_MAX_DIFF_BYTES);
                let total = files.len();

                json!({
                    "mode": "commit",
                    "hash": hash,
                    "shortHash": short,
                    "author": author,
                    "date": date,
                    "subject": subject,
                    "body": body,
                    "files": files,
                    "total": total,
                    "filteredSensitive": filtered_sensitive,
                    "diff": diff_text,
                    "truncated": diff_output.truncated || display_truncated,
                })
            } else {
                // File mode: the blob is read through the tree entry, never through a
                // caller-controlled object spec, and binary content fails UTF-8 validation.
                let oid = resolve_tree_blob(self, tool, &commit_sha, &rel_path).await?;
                let bytes = read_blob_bytes(self, tool, &oid, GIT_SHOW_MAX_BLOB_BYTES).await?;
                let text =
                    std::str::from_utf8(&bytes).map_err(|_| CodeModeError::HostToolError {
                        tool: tool.to_string(),
                        message: format!(
                            "path {rel_path:?} is not valid UTF-8 text at commit {commit_sha}"
                        ),
                    })?;
                let (content, start, end, total_lines) =
                    slice_lines(text, req.start_line, req.end_line);
                let (content, truncated) = bounded_text(&content, GIT_SHOW_MAX_CONTENT_BYTES);

                json!({
                    "mode": "file",
                    "rev": rev,
                    "commitSha": commit_sha,
                    "path": path.clone().unwrap_or_default(),
                    "startLine": start,
                    "endLine": end,
                    "totalLines": total_lines,
                    "content": content,
                    "truncated": truncated,
                })
            };

            self.remember(key, &value);
            let mode = path.as_ref().map_or("commit", |_| "file");
            let decision = self.exploration_check(
                &git_show_target(mode, &commit_sha, &path),
                path.as_ref()
                    .map(|_| (req.start_line.unwrap_or(1), req.end_line.unwrap_or(1))),
            );
            apply_exploration_decision(&mut value, decision, tool)?;
            Ok(value)
        })
    }
    fn git_restore(&self, req: GitRestoreRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let tool = "tools.gitRestore";
            self.exploration_mutation();
            // A live symlink at the target must be refused before policy resolution
            // canonicalizes it away onto its target: that would silently retarget the restore
            // (and the tree path) onto a different file than the caller named.
            let candidate = if Path::new(&req.path).is_absolute() {
                PathBuf::from(&req.path)
            } else {
                self.workspace.join(&req.path)
            };
            if let Ok(meta) = tokio::fs::symlink_metadata(&candidate).await
                && !meta.file_type().is_file()
            {
                return Err(CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message: format!(
                        "path {:?} already exists and is not a regular file; \
                         gitRestore refuses to overwrite symlinks and directories",
                        req.path
                    ),
                });
            }
            let path = self.policy.check_write(Path::new(&req.path))?;
            let source = req
                .source
                .as_deref()
                .map(str::trim)
                .filter(|source| !source.is_empty())
                .unwrap_or("HEAD")
                .to_string();
            validate_git_commit_rev(&source).map_err(|message| CodeModeError::HostToolError {
                tool: tool.to_string(),
                message,
            })?;
            // Historical restores are pinned to the workspace itself: the tree lookup is
            // relative to the repository root, so a path that only passes through an extra
            // root has no meaning there.
            let rel_path = path
                .strip_prefix(&self.workspace)
                .map_err(|_| CodeModeError::PolicyDenied {
                    tool: tool.to_string(),
                    reason: format!(
                        "path {:?} is outside the workspace; gitRestore requires a workspace path",
                        req.path
                    ),
                })?
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if rel_path.is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message: "gitRestore requires a single file path inside the workspace"
                        .to_string(),
                });
            }
            let commit_sha = resolve_commit_sha(self, tool, &source).await?;
            let oid = match resolve_tree_blob(self, tool, &commit_sha, &rel_path).await {
                Ok(oid) => oid,
                Err(err) => {
                    let message = err.to_string();
                    if message.contains("does not exist at commit") {
                        return Err(CodeModeError::HostToolError {
                            tool: tool.to_string(),
                            message: format!(
                                "path {rel_path:?} does not exist at commit {commit_sha}; \
                                 gitRestore never deletes a file that is absent from the source \
                                 commit — use tools.deleteFile for an untracked file"
                            ),
                        });
                    }
                    return Err(err);
                }
            };
            let bytes = read_blob_bytes(self, tool, &oid, GIT_SHOW_MAX_BLOB_BYTES).await?;
            let text = std::str::from_utf8(&bytes).map_err(|_| CodeModeError::HostToolError {
                tool: tool.to_string(),
                message: format!(
                    "path {rel_path:?} at commit {commit_sha} is not valid UTF-8 text; \
                     gitRestore only restores text files"
                ),
            })?;
            // The git mode decides the executable bit on Unix; the blob alone does not carry it,
            // so the mode is read back from the tree entry that was just resolved.
            let mode = self
                .run_git_readonly(tool, &["ls-tree", "-z", &commit_sha, "--", &rel_path])
                .await?
                .stdout;
            let mode = require_utf8(tool, &mode)?
                .trim_end_matches('\0')
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            if mode != "100644" && mode != "100755" {
                return Err(CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message: format!(
                        "path {rel_path:?} is not a regular file at commit {commit_sha} (mode {mode})"
                    ),
                });
            }
            // An existing target must be a plain file: following a symlink or replacing a
            // directory would write outside the single checked path.
            let (existed, old_text) = match tokio::fs::symlink_metadata(&path).await {
                Ok(meta) => {
                    if !meta.file_type().is_file() {
                        return Err(CodeModeError::HostToolError {
                            tool: tool.to_string(),
                            message: format!(
                                "path {rel_path:?} already exists and is not a regular file; \
                                 gitRestore refuses to overwrite symlinks and directories"
                            ),
                        });
                    }
                    let old_text = match tokio::fs::read_to_string(&path).await {
                        Ok(current) if current.len() <= 64 * 1024 => Some(current),
                        _ => None,
                    };
                    (true, old_text)
                }
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => (false, None),
                Err(source) => {
                    return Err(CodeModeError::Core(workbee_core::CoreError::Io {
                        path: path.clone(),
                        source,
                    }));
                }
            };
            let temp = self.stage_file(&path, text).await?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let permissions = if mode == "100755" { 0o755 } else { 0o644 };
                if let Err(source) =
                    tokio::fs::set_permissions(&temp, std::fs::Permissions::from_mode(permissions))
                        .await
                {
                    let _ = tokio::fs::remove_file(&temp).await;
                    return Err(CodeModeError::Core(workbee_core::CoreError::Io {
                        path: temp,
                        source,
                    }));
                }
            }
            #[cfg(not(unix))]
            let _ = &mode;
            if let Err(source) = tokio::fs::rename(&temp, &path).await {
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(CodeModeError::Core(workbee_core::CoreError::Io {
                    path: path.clone(),
                    source,
                }));
            }
            self.invalidate_path(&path);
            let range = byte_span_to_range(text, 0, text.len());
            let (changes, _) = change_entries(None, text, &[range]);
            let (old_diff, new_diff, diff_truncated) = diff_payload(old_text.as_deref(), text);
            let mut value = json!({
                "path": req.path,
                "source": source,
                "commitSha": commit_sha,
                "restored": true,
                "bytes": text.len(),
                "created": !existed,
                "changes": changes,
            });
            if let Some(old) = old_diff {
                value["oldText"] = Value::String(old);
            }
            if let Some(new) = new_diff {
                value["newText"] = Value::String(new);
            }
            if diff_truncated {
                value["diffTruncated"] = Value::Bool(true);
            }
            Ok(value)
        })
    }
    fn apply_patch(&self, req: ApplyPatchRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.exploration_mutation();
            let sections = split_patch_sections(&req.patch);
            if sections.is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.applyPatch".to_string(),
                    message: "patch is empty".to_string(),
                });
            }
            let pin = req.path.trim();

            // Resolve every section's target and validate each distinct file (read + write,
            // i.e. scope and sensitive paths) before touching the filesystem.
            let mut targets: Vec<(PathBuf, String)> = Vec::new();
            let mut section_target: Vec<usize> = Vec::with_capacity(sections.len());
            for (index, section) in sections.iter().enumerate() {
                if section.deletes_file {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.applyPatch".to_string(),
                        message: format!(
                            "patch section {} deletes a file; use tools.deleteFile",
                            index + 1
                        ),
                    });
                }
                if section.target.is_some() && !section.has_hunk {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.applyPatch".to_string(),
                        message: format!(
                            "patch section {} has file headers but no hunks",
                            index + 1
                        ),
                    });
                }
                let name = match (pin, section.target.as_deref()) {
                    ("", None) => {
                        return Err(CodeModeError::HostToolError {
                            tool: "tools.applyPatch".to_string(),
                            message: format!(
                                "patch section {} has no file header; pass path for a headerless patch",
                                index + 1
                            ),
                        });
                    }
                    ("", Some(target)) => target.to_string(),
                    (path, Some(target)) if target != path => {
                        return Err(CodeModeError::HostToolError {
                            tool: "tools.applyPatch".to_string(),
                            message: format!(
                                "patch section {} targets '{target}' but path is '{path}'; omit path for a multi-file patch",
                                index + 1
                            ),
                        });
                    }
                    (path, _) => path.to_string(),
                };
                let resolved = self.policy.check_read(Path::new(&name))?;
                self.policy.check_write(Path::new(&name))?;
                let position = match targets.iter().position(|(path, _)| *path == resolved) {
                    Some(position) => position,
                    None => {
                        targets.push((resolved, name));
                        targets.len() - 1
                    }
                };
                section_target.push(position);
            }

            // Load every pre-image and apply all sections in memory. Nothing is written unless
            // every section applies cleanly to every file.
            let mut working: Vec<WorkingFile> = Vec::with_capacity(targets.len());
            for (path, name) in targets {
                let original = match tokio::fs::read_to_string(&path).await {
                    Ok(text) => Some(text),
                    Err(source) if source.kind() == std::io::ErrorKind::NotFound => None,
                    Err(source) => {
                        return Err(CodeModeError::Core(workbee_core::CoreError::Io {
                            path,
                            source,
                        }));
                    }
                };
                working.push(WorkingFile {
                    name,
                    path,
                    text: original.clone().unwrap_or_default(),
                    original,
                    ranges: Vec::new(),
                });
            }

            for (section, position) in sections.iter().zip(&section_target) {
                let file = &mut working[*position];
                let is_new_file = file.original.is_none() || section.creates_file;
                if section.creates_file && file.original.as_deref().is_some_and(|t| !t.is_empty()) {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.applyPatch".to_string(),
                        message: format!(
                            "{}: file already exists; patch it without a creation header",
                            file.name
                        ),
                    });
                }
                let (updated, ranges) =
                    apply_unified_patch_with_spans(&file.text, &section.text, is_new_file)
                        .map_err(|message| CodeModeError::HostToolError {
                            tool: "tools.applyPatch".to_string(),
                            message: format!("{}: {message}", file.name),
                        })?;
                file.text = updated;
                file.ranges.extend(ranges);
            }

            // Stage every file first, then commit the renames as one unit.
            let mut staged = Vec::with_capacity(working.len());
            for file in &working {
                match self.stage_file(&file.path, &file.text).await {
                    Ok(temp) => staged.push(StagedWrite {
                        path: file.path.clone(),
                        temp,
                        original: file.original.clone(),
                    }),
                    Err(err) => {
                        for write in staged {
                            let _ = tokio::fs::remove_file(&write.temp).await;
                        }
                        return Err(err);
                    }
                }
            }
            self.commit_staged_writes(staged).await?;

            let total = working.len();
            let entries: Vec<Value> = working
                .iter()
                .map(|file| {
                    let (old_text, new_text, diff_truncated) =
                        diff_payload(file.original.as_deref(), &file.text);
                    let mut entry = json!({
                        "path": file.name,
                        "bytes": file.text.len(),
                        "created": file.original.is_none(),
                    });
                    if let Some(old) = old_text {
                        entry["oldText"] = Value::String(old);
                    }
                    if let Some(new) = new_text {
                        entry["newText"] = Value::String(new);
                    }
                    if diff_truncated {
                        entry["diffTruncated"] = Value::Bool(true);
                    }
                    entry
                })
                .collect();
            let mut value = json!({ "files": entries, "total": total });
            let mut changes = Vec::new();
            let mut changes_truncated = false;
            'files: for file in &working {
                let (entries, truncated) =
                    change_entries(Some(&file.name), &file.text, &file.ranges);
                changes_truncated |= truncated;
                for entry in entries {
                    if changes.len() >= MAX_REPORTED_CHANGES {
                        changes_truncated = true;
                        break 'files;
                    }
                    changes.push(entry);
                }
            }
            value["changes"] = json!(changes);
            if changes_truncated {
                value["changesTruncated"] = Value::Bool(true);
            }
            if total == 1 {
                // Preserve the single-file result shape older callers rely on.
                let only = value["files"][0].clone();
                value["path"] = only["path"].clone();
                value["bytes"] = only["bytes"].clone();
                value["created"] = only["created"].clone();
            }
            Ok(value)
        })
    }

    fn edit_file(&self, req: EditFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.exploration_mutation();
            let path = self.policy.check_read(Path::new(&req.path))?;
            self.policy.check_write(Path::new(&req.path))?;
            let (original, is_new_file) = match tokio::fs::read_to_string(&path).await {
                Ok(text) => (text, false),
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                    (String::new(), true)
                }
                Err(source) => {
                    return Err(CodeModeError::Core(workbee_core::CoreError::Io {
                        path: path.clone(),
                        source,
                    }));
                }
            };

            let (updated, replacements, edits_applied, ranges) = match &req.edits {
                Some(edits) => {
                    if !req.old_text.is_empty()
                        || !req.new_text.is_empty()
                        || req.replace_all
                        || req.expected_line.is_some()
                    {
                        return Err(CodeModeError::HostToolError {
                            tool: "tools.editFile".to_string(),
                            message: "pass either edits or oldText/newText, not both".to_string(),
                        });
                    }
                    let (text, count, ranges) = apply_edit_operations(&original, edits, &req.path)?;
                    (text, count, edits.len(), ranges)
                }
                None => {
                    if req.old_text.is_empty() {
                        if !is_new_file && !original.is_empty() {
                            return Err(CodeModeError::HostToolError {
                                tool: "tools.editFile".to_string(),
                                message: format!(
                                    "oldText is empty but '{}' already exists and is non-empty; provide oldText to replace",
                                    req.path
                                ),
                            });
                        }
                        let range = byte_span_to_range(&req.new_text, 0, req.new_text.len());
                        (req.new_text.clone(), 1usize, 1usize, vec![range])
                    } else {
                        let operation = EditOperation {
                            old_text: req.old_text.clone(),
                            new_text: req.new_text.clone(),
                            replace_all: req.replace_all,
                            expected_line: req.expected_line,
                        };
                        let (text, count, ranges) = apply_edit_operations(
                            &original,
                            std::slice::from_ref(&operation),
                            &req.path,
                        )?;
                        (text, count, 1usize, ranges)
                    }
                }
            };

            // The whole file is written once, so a failing edit never leaves a partial result.
            self.write_file_atomic(&path, &updated).await?;
            let (changes, changes_truncated) = change_entries(None, &updated, &ranges);
            let (old_text, new_text, diff_truncated) = diff_payload(Some(&original), &updated);
            let mut value = json!({
                "path": req.path,
                "bytes": updated.len(),
                "replacements": replacements,
                "edits": edits_applied,
                "created": is_new_file,
                "changes": changes,
            });
            if let Some(old) = old_text {
                value["oldText"] = Value::String(old);
            }
            if let Some(new) = new_text {
                value["newText"] = Value::String(new);
            }
            if diff_truncated {
                value["diffTruncated"] = Value::Bool(true);
            }
            if changes_truncated {
                value["changesTruncated"] = Value::Bool(true);
            }
            Ok(value)
        })
    }

    fn write_file(&self, req: WriteFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.exploration_mutation();
            let path = self.policy.check_write(Path::new(&req.path))?;
            let existed = tokio::fs::metadata(&path).await.is_ok();
            let old_text = if existed && !workbee_core::is_sensitive_path(&path) {
                match tokio::fs::read_to_string(&path).await {
                    Ok(text) if text.len() <= 64 * 1024 => Some(text),
                    _ => None,
                }
            } else {
                None
            };
            self.write_file_atomic(&path, &req.content).await?;
            let range = byte_span_to_range(&req.content, 0, req.content.len());
            let (changes, _) = change_entries(None, &req.content, &[range]);
            let (old_diff, new_diff, diff_truncated) =
                diff_payload(old_text.as_deref(), &req.content);
            let mut value = json!({
                "path": req.path,
                "bytes": req.content.len(),
                "created": !existed,
                "changes": changes,
            });
            if let Some(old) = old_diff {
                value["oldText"] = Value::String(old);
            }
            if let Some(new) = new_diff {
                value["newText"] = Value::String(new);
            }
            if diff_truncated {
                value["diffTruncated"] = Value::Bool(true);
            }
            Ok(value)
        })
    }

    fn delete_file(&self, req: DeleteFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.exploration_mutation();
            let path = self.policy.check_write(Path::new(&req.path))?;
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {
                    self.invalidate_path(&path);
                    Ok(json!({ "path": req.path, "deleted": true }))
                }
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                    Ok(json!({ "path": req.path, "deleted": false }))
                }
                Err(source) => Err(CodeModeError::Core(workbee_core::CoreError::Io {
                    path,
                    source,
                })),
            }
        })
    }

    fn move_file(&self, req: MoveFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.exploration_mutation();
            let from = self.policy.check_write(Path::new(&req.from))?;
            let to = self.policy.check_write(Path::new(&req.to))?;
            // Policy checks cover only the two paths, so a directory move would carry entries
            // that were never checked; overwriting would silently drop the target's content.
            let is_regular_file = tokio::fs::symlink_metadata(&from)
                .await
                .is_ok_and(|meta| meta.file_type().is_file());
            if !is_regular_file {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.moveFile".to_string(),
                    message: format!("source '{}' is not a regular file", req.from),
                });
            }
            if tokio::fs::symlink_metadata(&to).await.is_ok() {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.moveFile".to_string(),
                    message: format!(
                        "target '{}' already exists; delete it first to replace it",
                        req.to
                    ),
                });
            }
            if let Some(parent) = to.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(|source| {
                    CodeModeError::Core(workbee_core::CoreError::Io {
                        path: parent.to_path_buf(),
                        source,
                    })
                })?;
            }
            tokio::fs::rename(&from, &to).await.map_err(|source| {
                CodeModeError::Core(workbee_core::CoreError::Io {
                    path: from.clone(),
                    source,
                })
            })?;
            // Both ends changed identity: the source is gone and the target now has new content.
            self.invalidate_path(&from);
            self.invalidate_path(&to);
            Ok(json!({ "from": req.from, "to": req.to, "moved": true }))
        })
    }

    fn run_preset(&self, req: RunPresetRequest) -> HostFuture<'_, Value> {
        preset_runner::run_preset(self, req)
    }

    fn publish_pr(&self, req: PublishPrRequest) -> HostFuture<'_, Value> {
        publish_pr::publish_pr(self, req)
    }

    fn diagnostics(&self, req: DiagnosticsRequest) -> HostFuture<'_, Value> {
        diagnostics::diagnostics(self, req)
    }
}

/// Slices `text` to the 1-based inclusive line range `[start_line, end_line]`.
///
/// Returns the selected lines joined by `\n`, the clamped start, the clamped end, and the file's
/// total line count. Out-of-range requests clamp instead of failing, which is what the previous
/// per-range cache lookups did.
fn slice_lines(
    text: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> (String, usize, usize, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let start = start_line.unwrap_or(1).max(1);
    let end = end_line.unwrap_or(lines.len().max(1)).max(start);
    let selected: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| index + 1 >= start && *index < end)
        .map(|(_, line)| *line)
        .collect();
    (selected.join("\n"), start, end, lines.len())
}

/// NUL-separated `git log` record: full hash, short hash, author, author date, subject.
const GIT_LOG_FORMAT: &str = "%H%x1f%h%x1f%an%x1f%aI%x1f%s";

/// Exploration identity of one `tools.gitDiff` call.
fn git_diff_target(path: &Option<String>, staged: bool, base: &Option<String>) -> String {
    format!(
        "gitDiff:{}|{staged}|{}",
        path.as_deref().unwrap_or(""),
        base.as_deref().unwrap_or("")
    )
}

/// Exploration identity of one `tools.gitLog` call.
fn git_log_target(limit: usize, path: &Option<String>) -> String {
    format!("gitLog:{limit}|{}", path.as_deref().unwrap_or(""))
}

/// Exploration identity of one `tools.gitShow` call, keyed by the resolved commit so that
/// `HEAD` and the full hash are the same target once the working tree moves.
fn git_show_target(mode: &str, commit_sha: &str, path: &Option<String>) -> String {
    format!(
        "gitShow:{mode}:{commit_sha}|{}",
        path.as_deref().unwrap_or("")
    )
}

/// Resolves `rev` to the full SHA of the commit it names.
///
/// `--end-of-options` keeps even a validated revision from being read as a flag, and
/// `rev^{commit}` peels tags and trees down to the commit object itself. The result is
/// re-checked as a 40-hex SHA so nothing downstream ever composes another object spec.
async fn resolve_commit_sha(
    host: &BrokerHostTools,
    tool: &str,
    rev: &str,
) -> Result<String, CodeModeError> {
    let peeled = format!("{rev}^{{commit}}");
    let output = host
        .run_git_readonly(
            tool,
            &["rev-parse", "--verify", "--end-of-options", &peeled],
        )
        .await?;
    if output.truncated {
        return Err(CodeModeError::HostToolError {
            tool: tool.to_string(),
            message: "git rev-parse output is too large to inspect safely".to_string(),
        });
    }
    let sha = require_utf8(tool, &output.stdout)?.trim().to_string();
    if sha.len() != 40 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(CodeModeError::HostToolError {
            tool: tool.to_string(),
            message: format!("revision {rev:?} did not resolve to a commit"),
        });
    }
    Ok(sha)
}

/// Resolves `rel_path` inside `commit_sha`'s tree to its blob OID.
///
/// Only ordinary files (`100644`/`100755`) are readable: symlinks, submodules and directories
/// are refused outright instead of being followed or listed. The empty result of `ls-tree`
/// means the path does not exist at that commit.
async fn resolve_tree_blob(
    host: &BrokerHostTools,
    tool: &str,
    commit_sha: &str,
    rel_path: &str,
) -> Result<String, CodeModeError> {
    let output = host
        .run_git_readonly(tool, &["ls-tree", "-z", commit_sha, "--", rel_path])
        .await?;
    if output.truncated {
        return Err(CodeModeError::HostToolError {
            tool: tool.to_string(),
            message: "git ls-tree output is too large to inspect safely".to_string(),
        });
    }
    let raw = require_utf8(tool, &output.stdout)?;
    let entry = raw.trim_end_matches('\0');
    if entry.is_empty() {
        return Err(CodeModeError::HostToolError {
            tool: tool.to_string(),
            message: format!("path {rel_path:?} does not exist at commit {commit_sha}"),
        });
    }
    let (meta, listed_path) =
        entry
            .split_once('\t')
            .ok_or_else(|| CodeModeError::HostToolError {
                tool: tool.to_string(),
                message: "unexpected git ls-tree output".to_string(),
            })?;
    if listed_path != rel_path {
        return Err(CodeModeError::HostToolError {
            tool: tool.to_string(),
            message: format!("path {rel_path:?} does not exist at commit {commit_sha}"),
        });
    }
    // `ls-tree` emits `<mode> SP <type> SP <oid> TAB <path>`: the second field is the object
    // type (`blob`/`tree`/`commit`), the OID is the third.
    let mut fields = meta.split_whitespace();
    let (mode, oid) = (fields.next(), (fields.next(), fields.next()));
    let (mode, oid) = (mode, oid.1);
    match (mode, oid) {
        (Some("100644") | Some("100755"), Some(oid)) => Ok(oid.to_string()),
        (Some(other), _) => Err(CodeModeError::HostToolError {
            tool: tool.to_string(),
            message: format!(
                "path {rel_path:?} is not a regular file at commit {commit_sha} (mode {other})"
            ),
        }),
        _ => Err(CodeModeError::HostToolError {
            tool: tool.to_string(),
            message: "unexpected git ls-tree output".to_string(),
        }),
    }
}

/// Reads one blob's raw bytes under a hard ceiling.
///
/// `run_git_readonly` already caps stdout at [`GIT_TOOL_RAW_OUTPUT_CAP`]; this additionally
/// refuses anything past `max_bytes` instead of silently handing back a partial file.
async fn read_blob_bytes(
    host: &BrokerHostTools,
    tool: &str,
    oid: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, CodeModeError> {
    let output = host
        .run_git_readonly(tool, &["cat-file", "-p", oid])
        .await?;
    if output.truncated || output.stdout.len() > max_bytes {
        return Err(CodeModeError::HostToolError {
            tool: tool.to_string(),
            message: format!("blob {oid} exceeds the {max_bytes}-byte inspection ceiling"),
        });
    }
    Ok(output.stdout)
}

/// Lines one read call really returned, as the exploration guard must see them.
///
/// The guard keys on the answer, not the request: a spill page is clamped to the per-read line
/// budget and a range may end past the last line, so recording the requested window would make
/// the next, untouched page look like a re-read of lines that were never returned. `None` (an
/// empty file, or a start past the end) covers no lines and so repeats no other read.
fn explored_range(start: usize, end: usize, total_lines: usize) -> Option<(usize, usize)> {
    if total_lines == 0 || start > total_lines {
        return None;
    }
    let start = start.max(1).min(total_lines);
    Some((start, end.clamp(start, total_lines)))
}

/// Combines two exploration decisions, keeping the most severe one (and its hint).
fn combine_exploration(current: NoOpDecision, next: NoOpDecision) -> NoOpDecision {
    fn severity(decision: &NoOpDecision) -> u8 {
        match decision {
            NoOpDecision::Allow => 0,
            NoOpDecision::Hint { .. } => 1,
            NoOpDecision::Blocked { .. } => 2,
        }
    }
    if severity(&next) >= severity(&current) {
        next
    } else {
        current
    }
}

/// Attaches a steering hint to a host tool result, or turns a block into its error.
fn apply_exploration_decision(
    value: &mut Value,
    decision: NoOpDecision,
    tool: &str,
) -> Result<(), CodeModeError> {
    match decision {
        NoOpDecision::Allow => Ok(()),
        NoOpDecision::Hint { hint, .. } => {
            if let Some(object) = value.as_object_mut() {
                object.insert("explorationHint".to_string(), Value::String(hint));
            }
            Ok(())
        }
        NoOpDecision::Blocked { hint, .. } => Err(CodeModeError::HostToolError {
            tool: tool.to_string(),
            message: hint,
        }),
    }
}

/// Decodes git stdout strictly: metadata that is parsed must not be silently mangled.
fn require_utf8<'a>(tool: &str, raw: &'a [u8]) -> Result<&'a str, CodeModeError> {
    std::str::from_utf8(raw).map_err(|err| CodeModeError::HostToolError {
        tool: tool.to_string(),
        message: format!("git output is not valid UTF-8: {err}"),
    })
}

/// Caps display text at `max_bytes`, keeping whole lines and character boundaries.
fn bounded_text(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut kept = &text[..cut];
    if let Some(position) = kept.rfind('\n') {
        kept = &kept[..=position];
    }
    (kept.to_string(), true)
}

/// Keeps only the diff sections whose old and new paths are both allowed.
///
/// Returns the kept diff text, how many sections were dropped as sensitive, and the new path of
/// every kept section. A header that cannot be parsed unambiguously drops its section: an
/// unvetted path is never rendered.
fn filter_diff_sections(
    diff: &str,
    is_sensitive: impl Fn(&str) -> bool,
) -> (String, usize, Vec<String>) {
    let mut kept = String::new();
    let mut dropped = 0usize;
    let mut files = Vec::new();
    let mut saw_section = false;
    let mut include_current = false;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            saw_section = true;
            include_current = match parse_diff_git_header(rest) {
                Some((old, new)) if !is_sensitive(&old) && !is_sensitive(&new) => {
                    files.push(new);
                    true
                }
                Some(_) => {
                    dropped += 1;
                    false
                }
                None => {
                    dropped += 1;
                    false
                }
            };
        }
        // Anything before the first section header is preamble, not file content.
        if saw_section && include_current {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    (kept, dropped, files)
}

/// Splits `a/<old> b/<new>` (or its C-quoted form) from a `diff --git` header line.
///
/// Returns `None` when the paths are ambiguous or not valid UTF-8, so the caller drops the
/// section instead of guessing which file it belongs to.
fn parse_diff_git_header(rest: &str) -> Option<(String, String)> {
    if rest.starts_with('"') {
        let (old, rest) = parse_c_quoted_path(rest)?;
        let (new, _) = parse_c_quoted_path(rest.trim_start())?;
        return Some((
            strip_diff_side(&old)?.to_string(),
            strip_diff_side(&new)?.to_string(),
        ));
    }
    // More than one ` b/` makes the split ambiguous (either path could contain it).
    if rest.matches(" b/").count() != 1 {
        return None;
    }
    let (old, new) = rest.rsplit_once(" b/")?;
    let old = old.strip_prefix("a/")?;
    Some((old.to_string(), new.to_string()))
}

/// Strips the `a/` or `b/` prefix git puts on header paths.
fn strip_diff_side(path: &str) -> Option<&str> {
    path.strip_prefix("a/").or_else(|| path.strip_prefix("b/"))
}

/// Parses one C-quoted path at the start of `rest`, returning the path and the remainder.
fn parse_c_quoted_path(rest: &str) -> Option<(String, &str)> {
    let mut chars = rest.char_indices();
    if chars.next()?.1 != '"' {
        return None;
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '"' => {
                let path = String::from_utf8(bytes).ok()?;
                return Some((path, &rest[index + 1..]));
            }
            '\\' => {
                let (_, escape) = chars.next()?;
                match escape {
                    'a' => bytes.push(0x07),
                    'b' => bytes.push(0x08),
                    'f' => bytes.push(0x0c),
                    'n' => bytes.push(b'\n'),
                    'r' => bytes.push(b'\r'),
                    't' => bytes.push(b'\t'),
                    'v' => bytes.push(0x0b),
                    '\\' => bytes.push(b'\\'),
                    '"' => bytes.push(b'"'),
                    digit @ '0'..='7' => {
                        let mut value = digit.to_digit(8)? as u8;
                        for _ in 0..2 {
                            match chars.clone().next() {
                                Some((_, next @ '0'..='7')) => {
                                    chars.next();
                                    value = value
                                        .checked_mul(8)?
                                        .checked_add(next.to_digit(8)? as u8)?;
                                }
                                _ => break,
                            }
                        }
                        bytes.push(value);
                    }
                    _ => return None,
                }
            }
            other => {
                let mut buffer = [0u8; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buffer).as_bytes());
            }
        }
    }
    None
}

/// One parsed `git status --porcelain=v1 -z` record.
struct GitStatusEntry {
    status: String,
    path: String,
    orig_path: Option<String>,
}

/// Parsed `git status --porcelain=v1 -z --branch` output.
#[derive(Default)]
struct GitStatusReport {
    branch: Option<String>,
    upstream: Option<String>,
    ahead: u64,
    behind: u64,
    entries: Vec<GitStatusEntry>,
}

/// Parses `git status --porcelain=v1 -z --branch` output.
fn parse_git_status_z(raw: &str) -> Result<GitStatusReport, String> {
    let mut report = GitStatusReport::default();
    let mut records = raw.split('\0');
    while let Some(record) = records.next() {
        if record.is_empty() {
            continue;
        }
        if let Some(header) = record.strip_prefix("## ") {
            parse_git_branch_header(header, &mut report);
            continue;
        }
        let bytes = record.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' {
            return Err(format!(
                "unexpected git status entry '{}'",
                record.escape_debug()
            ));
        }
        let status = record
            .get(..2)
            .ok_or_else(|| "git status entry is not valid UTF-8".to_string())?
            .trim()
            .to_string();
        let path = record
            .get(3..)
            .ok_or_else(|| "git status entry is not valid UTF-8".to_string())?
            .to_string();
        // Rename (`R`) and copy (`C`) records carry the original path as the next NUL field.
        let orig_path = if status.contains('R') || status.contains('C') {
            records
                .next()
                .filter(|orig| !orig.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        report.entries.push(GitStatusEntry {
            status,
            path,
            orig_path,
        });
    }
    Ok(report)
}

/// Parses the part of the `## ` header after the marker.
fn parse_git_branch_header(header: &str, report: &mut GitStatusReport) {
    if let Some(branch) = header.strip_prefix("No commits yet on ") {
        report.branch = Some(branch.trim().to_string());
        return;
    }
    if header.starts_with("HEAD (no branch)") {
        return;
    }
    let (head, tail) = match header.split_once("...") {
        Some((head, tail)) => (head, Some(tail)),
        None => (header, None),
    };
    let head = head.split(" [").next().unwrap_or(head).trim();
    if !head.is_empty() {
        report.branch = Some(head.to_string());
    }
    let Some(tail) = tail else {
        return;
    };
    let (name, annotation) = match tail.split_once(" [") {
        Some((name, annotation)) => (name.trim(), Some(annotation.trim_end_matches(']'))),
        None => (tail.trim(), None),
    };
    if !name.is_empty() && name != "(gone)" {
        report.upstream = Some(name.to_string());
    }
    if let Some(annotation) = annotation {
        for part in annotation.split(',') {
            let part = part.trim();
            if let Some(count) = part.strip_prefix("ahead ") {
                report.ahead = count.parse().unwrap_or(0);
            } else if let Some(count) = part.strip_prefix("behind ") {
                report.behind = count.parse().unwrap_or(0);
            }
        }
    }
}

/// Parses NUL-separated `git log -z` records produced by [`GIT_LOG_FORMAT`].
fn parse_git_log_z(raw: &str) -> Result<Vec<Value>, String> {
    let mut commits = Vec::new();
    for record in raw.split('\0').filter(|record| !record.is_empty()) {
        let mut fields = record.split('\x1f');
        let (Some(hash), Some(short), Some(author), Some(date)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err("unexpected git log record".to_string());
        };
        // The subject is the rest of the record; a literal separator inside it stays intact.
        let subject = fields.collect::<Vec<_>>().join("\x1f");
        commits.push(json!({
            "hash": hash,
            "shortHash": short,
            "author": author,
            "date": date,
            "subject": subject,
        }));
    }
    Ok(commits)
}

#[derive(Debug)]
struct PatchHunk<'a> {
    /// 1-indexed starting line in the original file when parsed from `@@ -N,... @@`, or `None`
    /// for headerless patches.
    old_start: Option<usize>,
    lines: Vec<HunkLine<'a>>,
}

#[derive(Debug)]
enum HunkLine<'a> {
    Context(&'a str),
    Remove(&'a str),
    Add(&'a str),
}

/// Parses the 1-indexed `old_start` from a unified diff hunk header (`@@ -50,6 +50,7 @@`).
fn parse_hunk_old_start(header: &str) -> Option<usize> {
    let rest = header.strip_prefix("@@")?.trim_start();
    let minus = rest.strip_prefix('-')?;
    let digits: String = minus.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<usize>().ok()
}

/// Applies a unified diff (single- or multi-hunk) or headerless patch to `original`.
///
/// Honors `@@ -old_start,old_count +new_start,new_count @@` hunk positions (with nearby fuzzy
/// matching when a model's line numbers drift slightly) and preserves blank context lines.
#[cfg(test)]
fn apply_unified_patch(original: &str, patch: &str, is_new_file: bool) -> Result<String, String> {
    apply_unified_patch_with_spans(original, patch, is_new_file).map(|(text, _)| text)
}

/// Like [`apply_unified_patch`], also returning the line range each hunk produced in the result.
fn apply_unified_patch_with_spans(
    original: &str,
    patch: &str,
    is_new_file: bool,
) -> Result<(String, Vec<ChangeRange>), String> {
    let source_lines: Vec<&str> = original.lines().collect();
    let patch_lines: Vec<&str> = patch.lines().collect();

    let mut hunks: Vec<PatchHunk<'_>> = Vec::new();
    let mut current: Option<PatchHunk<'_>> = None;
    let mut idx = 0usize;

    while idx < patch_lines.len() {
        let line = patch_lines[idx];
        if line.starts_with("@@") {
            if let Some(hunk) = current.take() {
                hunks.push(hunk);
            }
            current = Some(PatchHunk {
                old_start: parse_hunk_old_start(line),
                lines: Vec::new(),
            });
            idx += 1;
            continue;
        }

        if current.is_none() {
            if line.trim().is_empty()
                || line.starts_with("diff --git ")
                || line.starts_with("new file mode ")
                || line.starts_with("deleted file mode ")
                || line.starts_with("index ")
            {
                idx += 1;
                continue;
            }
            if line.starts_with("--- ")
                && patch_lines
                    .get(idx + 1)
                    .is_some_and(|next| next.starts_with("+++ "))
            {
                idx += 2;
                continue;
            }
            current = Some(PatchHunk {
                old_start: None,
                lines: Vec::new(),
            });
        }

        if line.starts_with("\\ No newline at end of file") {
            idx += 1;
            continue;
        }

        let hunk = current.as_mut().expect("current hunk initialized");
        if let Some(text) = line.strip_prefix('+') {
            hunk.lines.push(HunkLine::Add(text));
        } else if let Some(text) = line.strip_prefix('-') {
            hunk.lines.push(HunkLine::Remove(text));
        } else if let Some(text) = line.strip_prefix(' ') {
            hunk.lines.push(HunkLine::Context(text));
        } else {
            // Preserve unprefixed blank lines inside hunks as blank context lines.
            hunk.lines.push(HunkLine::Context(line));
        }
        idx += 1;
    }
    if let Some(hunk) = current {
        hunks.push(hunk);
    }

    let mut output: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    let mut ranges: Vec<ChangeRange> = Vec::new();

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        let expected_old: Vec<&str> = hunk
            .lines
            .iter()
            .filter_map(|l| match l {
                HunkLine::Context(s) | HunkLine::Remove(s) => Some(*s),
                HunkLine::Add(_) => None,
            })
            .collect();

        let match_pos = if expected_old.is_empty() {
            // Pure insertion hunk (e.g. new file or `@@ -0,0 +1,N @@` or headerless `+line`).
            // For a zero-count hunk the unified-diff `old_start` is already the 0-indexed
            // insertion point (0 = file head, 5 = after line 5), so no `saturating_sub(1)` here.
            let desired = hunk.old_start.unwrap_or(cursor);
            desired.max(cursor).min(source_lines.len())
        } else {
            let hint = hunk
                .old_start
                .map(|s| s.saturating_sub(1))
                .unwrap_or(cursor)
                .max(cursor);
            find_hunk_position(&source_lines, cursor, hint, &expected_old).ok_or_else(|| {
                format!(
                    "patch context mismatch in hunk {} near line {}",
                    hunk_idx + 1,
                    hint + 1
                )
            })?
        };

        output.extend(
            source_lines[cursor..match_pos]
                .iter()
                .map(|line| (*line).to_string()),
        );
        let range_start = output.len() + 1;
        for line in &hunk.lines {
            match line {
                HunkLine::Context(text) | HunkLine::Add(text) => output.push((*text).to_string()),
                HunkLine::Remove(_) => {}
            }
        }
        ranges.push(ChangeRange {
            start_line: range_start,
            end_line: output.len().max(range_start),
        });
        cursor = match_pos + expected_old.len();
    }

    output.extend(
        source_lines[cursor..]
            .iter()
            .map(|line| (*line).to_string()),
    );

    if is_new_file && output.is_empty() {
        Ok((String::new(), ranges))
    } else {
        Ok((format!("{}\n", output.join("\n")), ranges))
    }
}

/// Byte span of one applied replacement, in the text as it stands after that replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Replacement {
    start: usize,
    end: usize,
}

/// Applies one replacement at `[offset, offset + old_len)` and shifts every recorded span.
///
/// Later edits can move earlier ones (an insertion above them, a replacement overlapping them),
/// so the tracked spans are adjusted before the new one is recorded. This is what lets the final
/// line ranges be reported against the fully edited text.
fn apply_replacement(
    current: &mut String,
    spans: &mut Vec<Replacement>,
    offset: usize,
    old_len: usize,
    new_text: &str,
) {
    let end = offset + old_len;
    let delta = new_text.len() as isize - old_len as isize;
    for span in spans.iter_mut() {
        if span.end <= offset {
            continue;
        }
        if span.start >= end {
            span.start = span.start.saturating_add_signed(delta);
            span.end = span.end.saturating_add_signed(delta);
        } else {
            span.start = span.start.min(offset);
            span.end = span
                .end
                .max(end)
                .saturating_add_signed(delta)
                .max(span.start);
        }
    }
    current.replace_range(offset..end, new_text);
    spans.push(Replacement {
        start: offset,
        end: offset + new_text.len(),
    });
}

/// Applies `edits` in order to `original`, returning the resulting text, the total number of
/// replacements, and the line range of every replacement in the final text.
///
/// Each edit runs against the text produced by the edits before it, so later edits may target
/// text an earlier edit introduced. The caller writes the file once at the end, which makes the
/// whole batch atomic: any failing edit aborts with the file untouched.
fn apply_edit_operations(
    original: &str,
    edits: &[EditOperation],
    path: &str,
) -> Result<(String, usize, Vec<ChangeRange>), CodeModeError> {
    if edits.is_empty() {
        return Err(CodeModeError::HostToolError {
            tool: "tools.editFile".to_string(),
            message: "edits must contain at least one replacement".to_string(),
        });
    }
    let mut current = original.to_string();
    let mut replacements = 0usize;
    let mut spans: Vec<Replacement> = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(CodeModeError::HostToolError {
                tool: "tools.editFile".to_string(),
                message: format!(
                    "edit {} has an empty oldText; use oldText/newText to create a file",
                    index + 1
                ),
            });
        }
        let matches: Vec<usize> = current
            .match_indices(&edit.old_text)
            .map(|(offset, _)| offset)
            .collect();
        if matches.is_empty() {
            return Err(CodeModeError::HostToolError {
                tool: "tools.editFile".to_string(),
                message: format!(
                    "edit {}: oldText not found in '{path}'{}",
                    index + 1,
                    if index == 0 {
                        String::new()
                    } else {
                        format!(" after {} earlier edit(s)", index)
                    }
                ),
            });
        }

        let offset = if let Some(expected) = edit.expected_line {
            let line_of = |offset: usize| current[..offset].matches('\n').count() + 1;
            let anchored: Vec<usize> = matches
                .iter()
                .copied()
                .filter(|offset| line_of(*offset) == expected)
                .collect();
            if anchored.is_empty() {
                let actual: Vec<usize> = matches.iter().map(|offset| line_of(*offset)).collect();
                return Err(CodeModeError::HostToolError {
                    tool: "tools.editFile".to_string(),
                    message: format!(
                        "edit {}: expectedLine {expected} but oldText starts at line(s) {actual:?} in '{path}'",
                        index + 1
                    ),
                });
            }
            anchored[0]
        } else {
            if matches.len() > 1 && !edit.replace_all {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.editFile".to_string(),
                    message: format!(
                        "edit {}: oldText matched {} times in '{path}'; include more surrounding context, pass replaceAll: true, or anchor with expectedLine",
                        index + 1,
                        matches.len()
                    ),
                });
            }
            matches[0]
        };

        if edit.replace_all {
            replacements += matches.len();
            // Replace from the last match backwards so the earlier offsets stay valid.
            for match_offset in matches.iter().rev() {
                apply_replacement(
                    &mut current,
                    &mut spans,
                    *match_offset,
                    edit.old_text.len(),
                    &edit.new_text,
                );
            }
        } else {
            replacements += 1;
            apply_replacement(
                &mut current,
                &mut spans,
                offset,
                edit.old_text.len(),
                &edit.new_text,
            );
        }
    }
    let mut ranges: Vec<ChangeRange> = spans
        .iter()
        .map(|span| byte_span_to_range(&current, span.start, span.end))
        .collect();
    ranges.sort_by_key(|range| (range.start_line, range.end_line));
    Ok((current, replacements, ranges))
}

fn find_hunk_position(
    source_lines: &[&str],
    min_pos: usize,
    hint: usize,
    expected: &[&str],
) -> Option<usize> {
    let matches_at = |pos: usize| -> bool {
        pos >= min_pos
            && pos + expected.len() <= source_lines.len()
            && source_lines[pos..pos + expected.len()] == *expected
    };

    if matches_at(hint) {
        return Some(hint);
    }

    // Search outward from `hint` so minor line-number drift in model-generated diffs still applies
    // cleanly at the nearest exact context match.
    let max_pos = source_lines.len().saturating_sub(expected.len());
    let max_delta = hint
        .saturating_sub(min_pos)
        .max(max_pos.saturating_sub(hint));
    for delta in 1..=max_delta {
        if let Some(before) = hint.checked_sub(delta)
            && before >= min_pos
            && matches_at(before)
        {
            return Some(before);
        }
        let after = hint.saturating_add(delta);
        if after <= max_pos && matches_at(after) {
            return Some(after);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::snapshot_stamp;
    use tempfile::tempdir;
    use workbee_core::{PolicyConfig, PolicyProfile};
    use workbee_sandbox::SandboxConfig as SandboxRunnerConfig;

    /// Builds a `ReadSpillRequest` for the tail/search tests; the tuple is
    /// `(query, case_sensitive, regex, context_lines, max_results)`.
    /// Search knobs for `read_spill_req`; the defaults mirror a plain literal search.
    #[derive(Default)]
    struct SpillSearch {
        query: Option<&'static str>,
        case_sensitive: bool,
        regex: bool,
        context_lines: Option<usize>,
        max_results: Option<usize>,
    }

    fn read_spill_req(
        id: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
        tail_lines: Option<usize>,
        search: SpillSearch,
    ) -> ReadSpillRequest {
        ReadSpillRequest {
            id: id.to_string(),
            start_line,
            end_line,
            tail_lines,
            query: search.query.map(str::to_string),
            context_lines: search.context_lines,
            max_results: search.max_results,
            case_sensitive: search.case_sensitive,
            regex: search.regex,
        }
    }
    fn test_host_tools(workspace: &Path, spills_dir: &Path) -> BrokerHostTools {
        let workspace = std::fs::canonicalize(workspace).expect("canonical workspace");
        let spills_dir = std::fs::canonicalize(spills_dir).expect("canonical spills");
        let policy = Arc::new(
            PolicyEngine::new(PolicyConfig {
                profile: PolicyProfile::Editor,
                worktree_root: workspace.clone(),
                scope_paths: vec!["**".to_string()],
                session_temp_dir: Some(spills_dir.clone()),
                allow_in_place: true,
                network_access: workbee_core::NetworkAccess::Deny,
                presets: workbee_core::PresetsConfig::default(),
                mcp_allowlist: std::collections::BTreeSet::new(),
                extra_read_roots: Vec::new(),
                extra_sensitive_patterns: Vec::new(),
                allow_sensitive_patterns: Vec::new(),
                allow_publish_pr: true,
            })
            .expect("policy"),
        );
        let sandbox = Arc::new(
            SandboxRunner::new(SandboxRunnerConfig {
                read_only: false,
                workspace_root: workspace.clone(),
                session_tmp_dir: Some(spills_dir.clone()),
                build_cache_dir: None,
                presets: workbee_core::PresetsConfig::default(),
                require_network_isolation: false,
                network_access: workbee_core::NetworkAccess::Deny,
                linux_limits: workbee_sandbox::LinuxResourceLimits::default(),
                sensitive: policy.sensitive_policy().clone(),
            })
            .expect("sandbox"),
        );
        BrokerHostTools {
            workspace: workspace.clone(),
            spills_dir: spills_dir.clone(),
            policy,
            cache: Arc::new(ReadCache::new(1024 * 1024)),
            cache_rejections: Arc::new(AtomicU64::new(0)),
            snapshot: snapshot_stamp(&workspace).expect("snapshot"),
            scheduler: Arc::new(Scheduler::new(
                4,
                2,
                Arc::new(crate::scheduler::RamGate::new(
                    Arc::new(crate::scheduler::FixedMemoryProbe::new(0.9)),
                    0.2,
                )),
            )),
            sandbox,
            meter: Arc::new(SessionMeter::default()),
            cancel: CancellationToken::new(),
            env: BTreeMap::new(),
            skill_dirs: Vec::new(),
            home_dir: None,
            preset_timeout: Duration::from_secs(30),
            session_deadline: tokio::time::Instant::now() + Duration::from_secs(3600),
            can_publish_pr: false,
            branch_name: None,
            base_commit: None,
            published_pr: Arc::new(std::sync::Mutex::new(None)),
            spill_read_max_lines: 200,
            spill_guard: SessionSpillGuard::with_limits(
                spills_dir.join("test_session"),
                workbee_core::DEFAULT_SPILL_THRESHOLD_BYTES,
                workbee_core::DEFAULT_PREVIEW_LINES,
            ),
            exploration: Arc::new(std::sync::Mutex::new(NoOpGuard::default())),
            session_id: "test-session".to_string(),
            publish_confirmations: None,
            events: tokio::sync::broadcast::channel(16).0,
        }
    }

    #[test]
    fn apply_unified_patch_handles_mid_file_multi_hunk_blank_lines_and_fuzzy_drift() {
        let mut lines = Vec::new();
        for i in 1..=60 {
            if i == 25 {
                lines.push(String::new());
            } else {
                lines.push(format!("line_{i:02}"));
            }
        }
        let original = format!("{}\n", lines.join("\n"));

        // Two hunks: first around line 24-26 (including a blank context line) and second
        // intentionally drifted (claims line 47 when target is actually at line 50).
        let patch = "\
--- a/sample.txt
+++ b/sample.txt
@@ -24,3 +24,3 @@
 line_24

-line_26
+line_26_updated
@@ -47,3 +47,3 @@
 line_50
-line_51
+line_51_updated
 line_52
";

        let updated = apply_unified_patch(&original, patch, false).expect("patch should apply");
        let out_lines: Vec<&str> = updated.lines().collect();
        assert_eq!(out_lines.len(), 60);
        assert_eq!(out_lines[23], "line_24");
        assert_eq!(out_lines[24], "");
        assert_eq!(out_lines[25], "line_26_updated");
        assert_eq!(out_lines[49], "line_50");
        assert_eq!(out_lines[50], "line_51_updated");
        assert_eq!(out_lines[51], "line_52");
    }

    #[test]
    fn apply_unified_patch_handles_new_file_and_headerless_patch() {
        let new_file_patch = "\
--- /dev/null
+++ b/new.txt
@@ -0,0 +1,2 @@
+alpha
+beta
";
        let created = apply_unified_patch("", new_file_patch, true).expect("new file patch");
        assert_eq!(created, "alpha\nbeta\n");

        let headerless = " alpha\n-beta\n+gamma\n";
        let patched = apply_unified_patch(&created, headerless, false).expect("headerless patch");
        assert_eq!(patched, "alpha\ngamma\n");
    }

    #[test]
    fn apply_unified_patch_pure_insertions_land_at_head_and_mid_file() {
        let original = "one\ntwo\nthree\nfour\nfive\n";

        // `@@ -0,0 +1,2 @@` inserts at the very head of a non-empty file.
        let head_patch = "\
--- a/f.txt
+++ b/f.txt
@@ -0,0 +1,2 @@
+zero_a
+zero_b
";
        let updated = apply_unified_patch(original, head_patch, false).expect("head insertion");
        assert_eq!(updated, "zero_a\nzero_b\none\ntwo\nthree\nfour\nfive\n");

        // `@@ -3,0 +4,2 @@` inserts after line 3 (0-indexed position 3), not after line 2.
        let mid_patch = "\
--- a/f.txt
+++ b/f.txt
@@ -3,0 +4,2 @@
+mid_a
+mid_b
";
        let updated = apply_unified_patch(original, mid_patch, false).expect("mid insertion");
        assert_eq!(updated, "one\ntwo\nthree\nmid_a\nmid_b\nfour\nfive\n");
    }

    #[tokio::test]
    async fn walk_files_skips_symlinks() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::write(ws.path().join(".env"), "TOKEN=1").expect("env");
        std::fs::write(ws.path().join("plain.txt"), "x").expect("plain");
        std::os::unix::fs::symlink(".env", ws.path().join("harmless.txt")).expect("symlink");
        let host = test_host_tools(ws.path(), spills.path());

        let names: Vec<String> = host
            .walk_files(&host.workspace, 100)
            .await
            .expect("walk")
            .iter()
            .filter_map(|path| path.file_name()?.to_str().map(str::to_string))
            .collect();
        assert_eq!(names, vec!["plain.txt".to_string()]);
    }

    /// Builds a tiny git-shaped tree: `.gitignore` and `.git/info/exclude` rules, a hidden
    /// `.github/` tree, an ignored `dist/`, a sensitive `.env` and a symlink.
    fn write_ignore_test_repo(ws: &Path) {
        std::fs::create_dir_all(ws.join(".git/info")).expect(".git/info");
        std::fs::create_dir_all(ws.join(".github/workflows")).expect("workflows");
        std::fs::create_dir_all(ws.join("src")).expect("src");
        std::fs::create_dir_all(ws.join("dist")).expect("dist");
        std::fs::write(ws.join(".gitignore"), "ignored.txt\ndist/\n").expect("gitignore");
        std::fs::write(ws.join(".git/info/exclude"), "excluded.txt\n").expect("exclude");
        std::fs::write(ws.join(".git/junk.txt"), "junk\n").expect("git junk");
        std::fs::write(ws.join(".github/workflows/ci.yml"), "name: ci\n").expect("ci");
        std::fs::write(ws.join("src/main.rs"), "fn main() {}\n").expect("main");
        std::fs::write(ws.join("ignored.txt"), "ignored\n").expect("ignored");
        std::fs::write(ws.join("excluded.txt"), "excluded\n").expect("excluded");
        std::fs::write(ws.join("dist/bundle.js"), "bundle\n").expect("bundle");
        std::fs::write(ws.join(".env"), "TOKEN=1\n").expect("env");
        std::os::unix::fs::symlink("src/main.rs", ws.join("link.txt")).expect("symlink");
    }

    fn listed_names(value: &Value) -> Vec<String> {
        value["files"]
            .as_array()
            .expect("files")
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    }

    #[tokio::test]
    async fn list_files_respects_gitignore_unless_include_ignored() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        write_ignore_test_repo(ws.path());
        let host = test_host_tools(ws.path(), spills.path());
        let list = |include_ignored: bool| ListFilesRequest {
            path: None,
            glob: None,
            max_results: None,
            include_ignored,
        };

        let default = host.list_files(list(false)).await.expect("list");
        let names = listed_names(&default);
        for expected in ["src/main.rs", ".github/workflows/ci.yml", ".gitignore"] {
            assert!(names.iter().any(|name| name == expected), "{names:?}");
        }
        for hidden in [
            "ignored.txt",
            "excluded.txt",
            "dist/bundle.js",
            ".env",
            "link.txt",
        ] {
            assert!(
                !names.iter().any(|name| name == hidden),
                "{hidden} must not be listed by default: {names:?}"
            );
        }
        assert!(
            !names.iter().any(|name| name.starts_with(".git/")),
            ".git contents must never be listed: {names:?}"
        );

        let all = host.list_files(list(true)).await.expect("list ignored");
        let names = listed_names(&all);
        for expected in ["ignored.txt", "excluded.txt", "dist/bundle.js"] {
            assert!(
                names.iter().any(|name| name == expected),
                "includeIgnored must surface {expected}: {names:?}"
            );
        }
        for hidden in [".env", "link.txt"] {
            assert!(
                !names.iter().any(|name| name == hidden),
                "{hidden} stays excluded with includeIgnored: {names:?}"
            );
        }
        assert!(
            !names.iter().any(|name| name.starts_with(".git/")),
            ".git stays excluded with includeIgnored: {names:?}"
        );
    }

    #[tokio::test]
    async fn walk_truncation_is_the_sorted_prefix_and_stable() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        for name in ["c.txt", "a.txt", "d.txt", "b.txt"] {
            std::fs::write(ws.path().join(name), name).expect("file");
        }
        let host = test_host_tools(ws.path(), spills.path());
        let relative = |paths: Vec<PathBuf>| -> Vec<String> {
            paths
                .iter()
                .map(|path| {
                    path.strip_prefix(&host.workspace)
                        .unwrap_or(path)
                        .to_string_lossy()
                        .into_owned()
                })
                .collect()
        };

        let first = relative(host.walk_files(&host.workspace, 2).await.expect("walk"));
        assert_eq!(first, vec!["a.txt".to_string(), "b.txt".to_string()]);
        let second = relative(
            host.walk_files(&host.workspace, 2)
                .await
                .expect("walk again"),
        );
        assert_eq!(first, second, "repeated walks must be identical");

        let listed = host
            .list_files(ListFilesRequest {
                path: None,
                glob: None,
                max_results: Some(2),
                include_ignored: false,
            })
            .await
            .expect("list");
        assert_eq!(listed_names(&listed), first);
    }

    #[tokio::test]
    async fn rg_candidates_and_fallback_walker_agree_on_the_same_repo() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join(".git")).expect(".git");
        std::fs::create_dir_all(ws.path().join(".hidden")).expect(".hidden");
        // The comment keeps the token in `.gitignore` itself, so it is a candidate too and
        // both listings cover exactly the same files.
        std::fs::write(ws.path().join(".gitignore"), "ignored.txt\n# NEEDLE\n").expect("gitignore");
        std::fs::write(ws.path().join(".git/junk.txt"), "NEEDLE\n").expect("git junk");
        std::fs::write(ws.path().join("a.txt"), "NEEDLE\n").expect("a");
        std::fs::write(ws.path().join(".hidden/b.txt"), "NEEDLE\n").expect("b");
        std::fs::write(ws.path().join("ignored.txt"), "NEEDLE\n").expect("ignored");
        std::os::unix::fs::symlink("a.txt", ws.path().join("link.txt")).expect("symlink");
        let host = test_host_tools(ws.path(), spills.path());
        let relative = |paths: &[PathBuf]| -> Vec<String> {
            let mut names: Vec<String> = paths
                .iter()
                .map(|path| {
                    path.strip_prefix(&host.workspace)
                        .unwrap_or(path)
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            names.sort();
            names
        };

        let walked = relative(&host.walk_files(&host.workspace, 1000).await.expect("walk"));
        assert_eq!(
            walked,
            vec![
                ".gitignore".to_string(),
                ".hidden/b.txt".to_string(),
                "a.txt".to_string(),
            ],
            "walker must skip ignored, .git and symlink entries"
        );
        // Without ripgrep installed there is nothing to agree with; the walker assertions
        // above still pin the fallback behaviour.
        if let Some(candidates) = host
            .rg_candidate_files(&host.workspace, "NEEDLE", None)
            .await
            .expect("rg candidates")
        {
            assert_eq!(relative(&candidates), walked);
        }
    }

    #[tokio::test]
    async fn find_symbols_skips_an_unreadable_candidate_and_keeps_scanning() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("src");
        // Sorts first and contains the query, but is not UTF-8, so its outline cannot load.
        std::fs::write(
            ws.path().join("src/a_latin1.rs"),
            b"// caf\xe9\npub struct NeedleLatin;\n",
        )
        .expect("latin1");
        std::fs::write(ws.path().join("src/b_ok.rs"), "pub struct NeedleOk;\n").expect("ok");
        let host = test_host_tools(ws.path(), spills.path());

        let found = host
            .find_symbols(FindSymbolsRequest {
                query: "Needle".to_string(),
                path: None,
                glob: None,
                kind: None,
            })
            .await
            .expect("find");
        assert_eq!(found["total"], 1, "{found}");
        assert_eq!(found["symbols"][0]["path"], "src/b_ok.rs", "{found}");
        assert_eq!(found["scannedFiles"], 1, "{found}");
    }

    #[tokio::test]
    async fn find_symbols_only_loads_candidate_files_into_the_shared_cache() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("src");
        std::fs::write(
            ws.path().join("src/candidate.rs"),
            "pub struct NeedleWidget;\n",
        )
        .expect("candidate");
        std::fs::write(
            ws.path().join("src/other.rs"),
            "pub struct OtherWidget;\nfn other_fn() {}\n",
        )
        .expect("other");
        let host = test_host_tools(ws.path(), spills.path());

        let found = host
            .find_symbols(FindSymbolsRequest {
                query: "NeedleWidget".to_string(),
                path: None,
                glob: None,
                kind: None,
            })
            .await
            .expect("find");
        assert_eq!(found["total"], 1, "{found}");
        assert_eq!(
            found["scannedFiles"], 1,
            "only the candidate is parsed: {found}"
        );
        assert_eq!(found["symbols"][0]["path"], "src/candidate.rs");
        // One query-cache miss and one candidate file-text miss; the non-candidate file was
        // never loaded into the shared cache.
        assert_eq!(host.meter.cache_counts(), (0, 2));
        for (relative, resident) in [("src/candidate.rs", true), ("src/other.rs", false)] {
            let path = host.workspace.join(relative);
            let stamp = FileStamp::from_metadata(&std::fs::metadata(&path).expect("metadata"));
            let key = FileKey::new(&host.workspace, &path);
            assert_eq!(
                host.cache.file_text(&key, stamp).is_some(),
                resident,
                "{relative} resident={resident}"
            );
        }

        // No candidate anywhere is an empty result, not an `rg` exit-1 error.
        let none = host
            .find_symbols(FindSymbolsRequest {
                query: "AbsentSymbolZzz".to_string(),
                path: None,
                glob: None,
                kind: None,
            })
            .await
            .expect("find without matches");
        assert_eq!(none["total"], 0, "{none}");
        assert_eq!(none["scannedFiles"], 0, "{none}");
        assert!(
            none["symbols"].as_array().is_some_and(Vec::is_empty),
            "{none}"
        );
    }

    #[tokio::test]
    async fn find_symbols_outline_cache_invalidates_when_the_file_changes() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("src");
        let lib = ws.path().join("src/lib.rs");
        std::fs::write(&lib, "pub struct Widget;\n").expect("lib");
        let host = test_host_tools(ws.path(), spills.path());
        let find = |query: &str| FindSymbolsRequest {
            query: query.to_string(),
            path: None,
            glob: None,
            kind: None,
        };
        let struct_line = |value: &Value| -> Option<u64> {
            value["symbols"].as_array()?.iter().find_map(|symbol| {
                (symbol["name"] == "Widget" && symbol["kind"] == "struct")
                    .then(|| symbol["line"].as_u64())
                    .flatten()
            })
        };

        let first = host.find_symbols(find("Widget")).await.expect("first find");
        assert_eq!(struct_line(&first), Some(1), "{first}");

        std::fs::write(
            &lib,
            "// header\n// more\npub struct Widget;\nimpl Widget {}\n",
        )
        .expect("rewrite");
        let second = host
            .find_symbols(find("Widg"))
            .await
            .expect("find after edit");
        assert_eq!(
            struct_line(&second),
            Some(3),
            "a changed stamp must re-parse instead of replaying the cached outline: {second}"
        );

        // A further query variant hits the refreshed outline cache: only the query-result
        // lookup itself misses.
        let (hits, misses) = host.meter.cache_counts();
        let third = host
            .find_symbols(find("Wid"))
            .await
            .expect("cached outline find");
        assert_eq!(struct_line(&third), Some(3), "{third}");
        assert_eq!(host.meter.cache_counts(), (hits, misses + 1));
    }

    #[tokio::test]
    async fn move_file_only_moves_regular_files_without_overwriting() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("pkg")).expect("mkdir pkg");
        std::fs::write(ws.path().join("pkg/.env"), "TOKEN=1").expect("env");
        std::fs::write(ws.path().join("a.txt"), "a").expect("a");
        std::fs::write(ws.path().join("b.txt"), "b").expect("b");
        let host = test_host_tools(ws.path(), spills.path());
        let mv = |from: &str, to: &str| MoveFileRequest {
            from: from.to_string(),
            to: to.to_string(),
        };

        host.move_file(mv("pkg", "pkg2"))
            .await
            .expect_err("directories must not be moved wholesale");
        assert!(ws.path().join("pkg/.env").exists());

        host.move_file(mv("a.txt", "b.txt"))
            .await
            .expect_err("existing targets must not be overwritten");
        assert_eq!(
            std::fs::read_to_string(ws.path().join("b.txt")).expect("b"),
            "b"
        );

        host.move_file(mv("a.txt", "moved/a.txt"))
            .await
            .expect("regular file moves");
        assert_eq!(
            std::fs::read_to_string(ws.path().join("moved/a.txt")).expect("moved"),
            "a"
        );
    }

    #[tokio::test]
    async fn broker_host_tools_edit_file_and_read_spill_work_with_guards() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(ws.path().join("src/lib.rs"), "foo\nbar\nfoo\n").expect("write lib.rs");

        let host = test_host_tools(ws.path(), spills.path());

        // Ambiguous match rejected when replace_all is false.
        let err = host
            .edit_file(EditFileRequest {
                path: "src/lib.rs".to_string(),
                old_text: "foo".to_string(),
                new_text: "baz".to_string(),
                replace_all: false,
                expected_line: None,
                edits: None,
            })
            .await
            .expect_err("ambiguous edit must fail");
        assert!(err.to_string().contains("matched 2 times"));

        // replace_all: true succeeds and replaces both occurrences.
        let res = host
            .edit_file(EditFileRequest {
                path: "src/lib.rs".to_string(),
                old_text: "foo".to_string(),
                new_text: "baz".to_string(),
                replace_all: true,
                expected_line: None,
                edits: None,
            })
            .await
            .expect("replace_all should succeed");
        assert_eq!(res["replacements"], 2);
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/lib.rs")).expect("read"),
            "baz\nbar\nbaz\n"
        );

        // Creating a brand-new file with empty old_text succeeds.
        let created = host
            .edit_file(EditFileRequest {
                path: "src/new_mod.rs".to_string(),
                old_text: String::new(),
                new_text: "pub const X: u32 = 1;\n".to_string(),
                replace_all: false,
                expected_line: None,
                edits: None,
            })
            .await
            .expect("new file via edit_file");
        assert_eq!(created["created"], true);

        // read_spill paginates cleanly and blocks path traversal.
        let mut spill_content = String::new();
        for i in 1..=250 {
            spill_content.push_str(&format!("spill-line-{i:03}\n"));
        }
        std::fs::write(spills.path().join("0001-exec.txt"), &spill_content).expect("write spill");

        let page = host
            .read_spill(ReadSpillRequest {
                id: "0001-exec.txt".to_string(),
                start_line: Some(10),
                end_line: Some(250),
                tail_lines: None,
                query: None,
                context_lines: None,
                max_results: None,
                case_sensitive: false,
                regex: false,
            })
            .await
            .expect("read spill page");
        assert_eq!(page["startLine"], 10);
        // Capped at 200 lines per call (10..=209).
        assert_eq!(page["endLine"], 209);
        assert_eq!(page["totalLines"], 250);
        assert!(page["content"].as_str().unwrap().contains("spill-line-010"));
        assert!(page["content"].as_str().unwrap().contains("spill-line-209"));

        let err = host
            .read_spill(ReadSpillRequest {
                id: "../escape.txt".to_string(),
                start_line: None,
                end_line: None,
                tail_lines: None,
                query: None,
                context_lines: None,
                max_results: None,
                case_sensitive: false,
                regex: false,
            })
            .await
            .expect_err("traversal must be denied");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }));
    }

    #[tokio::test]
    async fn broker_host_tools_read_spill_tail_and_search_modes() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        let host = test_host_tools(ws.path(), spills.path());
        let content =
            "alpha\nError[E0308]: mismatched types\nbeta\nerror: something failed\ngamma\ndelta\n"
                .to_string();
        std::fs::write(spills.path().join("0002-exec.txt"), &content).expect("write spill");

        // Tail mode returns the last lines with their real line numbers.
        let tail = host
            .read_spill(read_spill_req(
                "0002-exec.txt",
                None,
                None,
                Some(2),
                SpillSearch::default(),
            ))
            .await
            .expect("tail read");
        assert_eq!(tail["startLine"], 5);
        assert_eq!(tail["endLine"], 6);
        assert_eq!(tail["totalLines"], 6);
        assert_eq!(tail["content"], "gamma\ndelta");

        // Literal search is the default: regex metacharacters in the query are plain text,
        // and matching is case-insensitive, so both error lines are found.
        let found = host
            .read_spill(read_spill_req(
                "0002-exec.txt",
                None,
                None,
                None,
                SpillSearch {
                    query: Some("error[E0308]"),
                    ..Default::default()
                },
            ))
            .await
            .expect("literal search");
        assert_eq!(found["total"], 1);
        assert_eq!(found["hits"][0]["line"], 2);
        assert_eq!(found["query"], "error[E0308]");
        assert_eq!(found["totalLines"], 6);
        assert_eq!(found["truncated"], false);

        // Case-insensitive literal search finds both casings with the default context.
        let both = host
            .read_spill(read_spill_req(
                "0002-exec.txt",
                None,
                None,
                None,
                SpillSearch {
                    query: Some("error"),
                    ..Default::default()
                },
            ))
            .await
            .expect("case-insensitive search");
        assert_eq!(both["total"], 2);
        assert_eq!(both["hits"][0]["contextBefore"][0]["line"], 1);
        assert_eq!(both["hits"][0]["contextAfter"][0]["line"], 3);

        // Case-sensitive literal search only matches the exact casing.
        let sensitive = host
            .read_spill(read_spill_req(
                "0002-exec.txt",
                None,
                None,
                None,
                SpillSearch {
                    query: Some("error"),
                    case_sensitive: true,
                    ..Default::default()
                },
            ))
            .await
            .expect("case-sensitive search");
        assert_eq!(sensitive["total"], 1);
        assert_eq!(sensitive["hits"][0]["line"], 4);

        // A line range restricts the search window.
        let windowed = host
            .read_spill(read_spill_req(
                "0002-exec.txt",
                Some(3),
                Some(6),
                None,
                SpillSearch {
                    query: Some("error"),
                    ..Default::default()
                },
            ))
            .await
            .expect("windowed search");
        assert_eq!(windowed["total"], 1);
        assert_eq!(windowed["hits"][0]["line"], 4);

        // maxResults caps the hits and reports truncation.
        let capped = host
            .read_spill(read_spill_req(
                "0002-exec.txt",
                None,
                None,
                None,
                SpillSearch {
                    query: Some("error"),
                    max_results: Some(1),
                    ..Default::default()
                },
            ))
            .await
            .expect("capped search");
        assert_eq!(capped["total"], 1);
        assert_eq!(capped["truncated"], true);

        // A valid regex is used when `regex: true`, still case-insensitive by default.
        let regexed = host
            .read_spill(read_spill_req(
                "0002-exec.txt",
                None,
                None,
                None,
                SpillSearch {
                    query: Some("^error:"),
                    regex: true,
                    ..Default::default()
                },
            ))
            .await
            .expect("regex search");
        assert_eq!(regexed["total"], 1);
        assert_eq!(regexed["hits"][0]["line"], 4);

        // An invalid regex is a clear host-tool error, not a silent literal fallback.
        let err = host
            .read_spill(read_spill_req(
                "0002-exec.txt",
                None,
                None,
                None,
                SpillSearch {
                    query: Some("error("),
                    regex: true,
                    ..Default::default()
                },
            ))
            .await
            .expect_err("invalid regex must fail");
        assert!(err.to_string().contains("invalid regex"), "{err}");

        // A different query on the same spill does not trip the exploration guard.
        let again = host
            .read_spill(read_spill_req(
                "0002-exec.txt",
                None,
                None,
                None,
                SpillSearch {
                    query: Some("gamma"),
                    ..Default::default()
                },
            ))
            .await
            .expect("second query on same spill");
        assert_eq!(again["total"], 1);
        assert_eq!(again["hits"][0]["line"], 5);

        // An unknown spill id stays a plain not-found error.
        let err = host
            .read_spill(read_spill_req(
                "missing.txt",
                None,
                None,
                None,
                SpillSearch::default(),
            ))
            .await
            .expect_err("missing spill must fail");
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[tokio::test]
    async fn broker_host_tools_search_text_handles_regex_fixed_strings_and_sensitive_exclusion() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(
            ws.path().join("src/main.rs"),
            "fn target_fn() { foo(bar); }\n",
        )
        .expect("write main.rs");
        std::fs::write(ws.path().join(".env"), "SECRET=target_fn\n").expect("write .env");

        let host = test_host_tools(ws.path(), spills.path());

        // Normal search finds src/main.rs and excludes sensitive .env.
        let res = host
            .search_text(SearchTextRequest {
                query: "target_fn".to_string(),
                path: None,
                glob: None,
                max_results: Some(20),
                context_lines: None,
                files_only: false,
                case_sensitive: false,
                multiline: false,
            })
            .await
            .expect("search_text");
        let hits = res["hits"].as_array().expect("hits array");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["path"], "src/main.rs");

        // Unbalanced regex (`foo(bar`) automatically retries as fixed-strings and still matches.
        let fixed = host
            .search_text(SearchTextRequest {
                query: "foo(bar".to_string(),
                path: None,
                glob: Some("*.rs".to_string()),
                max_results: Some(20),
                context_lines: None,
                files_only: false,
                case_sensitive: false,
                multiline: false,
            })
            .await
            .expect("fixed-string fallback search_text");
        let fixed_hits = fixed["hits"].as_array().expect("fixed hits");
        assert_eq!(fixed_hits.len(), 1);
        assert_eq!(fixed_hits[0]["path"], "src/main.rs");
    }

    #[tokio::test]
    async fn broker_host_tools_search_text_supports_context_files_only_case_and_multiline() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(
            ws.path().join("src/main.rs"),
            "fn first() {}\nfn needle() {}\nfn third() {}\n",
        )
        .expect("write main.rs");
        std::fs::write(ws.path().join("src/other.rs"), "// nothing here\n")
            .expect("write other.rs");

        let host = test_host_tools(ws.path(), spills.path());
        let base = |query: &str| SearchTextRequest {
            query: query.to_string(),
            path: None,
            glob: None,
            max_results: Some(20),
            context_lines: None,
            files_only: false,
            case_sensitive: false,
            multiline: false,
        };

        // contextLines attaches the surrounding lines to each hit.
        let res = host
            .search_text(SearchTextRequest {
                context_lines: Some(1),
                ..base("needle")
            })
            .await
            .expect("context search");
        let hits = res["hits"].as_array().expect("hits");
        assert_eq!(hits.len(), 1, "{res}");
        assert_eq!(hits[0]["line"], 2);
        assert_eq!(hits[0]["contextBefore"][0]["line"], 1);
        assert_eq!(hits[0]["contextBefore"][0]["text"], "fn first() {}");
        assert_eq!(hits[0]["contextAfter"][0]["line"], 3);
        assert_eq!(hits[0]["contextAfter"][0]["text"], "fn third() {}");

        // filesOnly returns each matching path once, without hits.
        let files = host
            .search_text(SearchTextRequest {
                files_only: true,
                ..base("fn")
            })
            .await
            .expect("files-only search");
        assert_eq!(files["files"], json!(["src/main.rs"]), "{files}");
        assert_eq!(files["total"], 1);

        // caseSensitive distinguishes `NEEDLE` from `needle`.
        let insensitive = host
            .search_text(base("NEEDLE"))
            .await
            .expect("case-insensitive search");
        assert_eq!(insensitive["total"], 1, "{insensitive}");
        let sensitive = host
            .search_text(SearchTextRequest {
                case_sensitive: true,
                ..base("NEEDLE")
            })
            .await
            .expect("case-sensitive search");
        assert_eq!(sensitive["total"], 0, "{sensitive}");

        // multiline matches across a line break.
        let multiline = host
            .search_text(SearchTextRequest {
                multiline: true,
                ..base("fn needle() {}\nfn third")
            })
            .await
            .expect("multiline search");
        assert_eq!(multiline["total"], 1, "{multiline}");
        let hit = &multiline["hits"][0];
        assert_eq!(hit["line"], 2);
        assert_eq!(hit["text"], "fn needle() {}\nfn third() {}");
    }

    #[tokio::test]
    async fn search_text_fallback_matches_ripgrep_result_shapes() {
        // The Rust walker only runs when `rg` is missing (or rejects the query), so this test
        // calls it directly: CI runners without ripgrep must see exactly what the rg path returns.
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(
            ws.path().join("src/main.rs"),
            "fn first() {}\nfn needle() {}\nfn third() {}\n",
        )
        .expect("write main.rs");
        let host = test_host_tools(ws.path(), spills.path());
        let options = SearchOptions {
            query: "fn needle() {}\nfn third",
            glob: None,
            max_results: 20,
            context_lines: 1,
            files_only: false,
            case_sensitive: false,
            multiline: true,
        };

        let value = host
            .search_text_fallback(&host.workspace.clone(), &options)
            .await
            .expect("fallback multiline search");
        let hits = value["hits"].as_array().expect("hits");
        assert_eq!(hits.len(), 1, "{value}");
        assert_eq!(hits[0]["line"], 2);
        // Full lines, not just the matched substring, and no rg-specific extra fields.
        assert_eq!(hits[0]["text"], "fn needle() {}\nfn third() {}");
        assert!(hits[0].get("endLine").is_none(), "{value}");
        assert_eq!(hits[0]["contextBefore"][0]["text"], "fn first() {}");

        // A multi-byte character whose lowercase form is longer must not shift line numbers.
        std::fs::write(
            ws.path().join("src/unicode.rs"),
            "\u{130} prefix\nfn needle() {}\nfn third() {}\n",
        )
        .expect("write unicode.rs");
        let unicode = host
            .search_text_fallback(
                &host.workspace.clone(),
                &SearchOptions {
                    glob: Some("unicode.rs"),
                    ..options
                },
            )
            .await
            .expect("fallback unicode multiline search");
        let hits = unicode["hits"].as_array().expect("unicode hits");
        assert_eq!(hits.len(), 1, "{unicode}");
        assert_eq!(hits[0]["line"], 2, "{unicode}");
        assert_eq!(
            hits[0]["text"], "fn needle() {}\nfn third() {}",
            "{unicode}"
        );

        let files = host
            .search_text_fallback(
                &host.workspace.clone(),
                &SearchOptions {
                    files_only: true,
                    ..options
                },
            )
            .await
            .expect("fallback files-only search");
        assert_eq!(
            files["files"],
            json!(["src/main.rs", "src/unicode.rs"]),
            "{files}"
        );

        // A single file works as the search root, exactly like `rg <file>`.
        let single = host
            .search_text_fallback(
                &host.workspace.join("src/main.rs"),
                &SearchOptions {
                    query: "third",
                    multiline: false,
                    ..options
                },
            )
            .await
            .expect("fallback single-file search");
        assert_eq!(single["total"], 1, "{single}");
        assert_eq!(single["hits"][0]["line"], 3, "{single}");
    }

    #[tokio::test]
    async fn broker_host_tools_outline_and_find_symbols_use_the_read_cache() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(
            ws.path().join("src/lib.rs"),
            "pub struct Widget;\n\nimpl Widget {\n    pub fn render(&self) -> u8 { 1 }\n}\n",
        )
        .expect("write lib.rs");
        std::fs::write(
            ws.path().join("src/app.ts"),
            "export class App {\n  run() {}\n}\n",
        )
        .expect("write app.ts");
        std::fs::write(ws.path().join(".env"), "SECRET=Widget\n").expect("write .env");

        let host = test_host_tools(ws.path(), spills.path());

        let outline = host
            .get_outline(GetOutlineRequest {
                path: "src/lib.rs".to_string(),
            })
            .await
            .expect("outline");
        assert_eq!(outline["language"], "rust");
        assert_eq!(outline["total"], 3, "{outline}");
        assert_eq!(outline["symbols"][0]["kind"], "struct");
        assert_eq!(outline["symbols"][0]["name"], "Widget");
        assert_eq!(outline["symbols"][1]["kind"], "impl");
        assert_eq!(outline["symbols"][2]["kind"], "method");
        assert_eq!(outline["symbols"][2]["container"], "Widget");

        // Re-outlining the same file answers from the query cache.
        let (hits, misses) = host.meter.cache_counts();
        host.get_outline(GetOutlineRequest {
            path: "src/lib.rs".to_string(),
        })
        .await
        .expect("cached outline");
        assert_eq!(host.meter.cache_counts(), (hits + 1, misses));

        // A sensitive target is denied before any read.
        let err = host
            .get_outline(GetOutlineRequest {
                path: ".env".to_string(),
            })
            .await
            .expect_err("sensitive outline target");
        assert!(
            matches!(
                err,
                CodeModeError::Core(workbee_core::CoreError::SensitivePathBlocked { .. })
            ),
            "{err:?}"
        );

        // An unsupported extension is reported instead of returning an empty outline.
        let err = host
            .get_outline(GetOutlineRequest {
                path: "src/notes.txt".to_string(),
            })
            .await
            .expect_err("unsupported language");
        assert!(err.to_string().contains("unsupported file type"), "{err}");

        let (hits, misses) = host.meter.cache_counts();
        let symbols = host
            .find_symbols(FindSymbolsRequest {
                query: "Widget".to_string(),
                path: None,
                glob: None,
                kind: None,
            })
            .await
            .expect("find symbols");
        assert_eq!(symbols["total"], 2, "{symbols}");
        let names: Vec<&str> = symbols["symbols"]
            .as_array()
            .expect("symbols")
            .iter()
            .map(|symbol| symbol["name"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(names, vec!["Widget", "Widget"]);
        // lib.rs's outline is already cached from getOutline (an outline-cache hit, so no
        // shared read-cache lookup), and app.ts is not even a candidate (it never mentions
        // `Widget`), so it is never loaded. The only movement is the query lookup miss.
        let (after_hits, after_misses) = host.meter.cache_counts();
        assert_eq!(after_hits, hits);
        assert_eq!(after_misses, misses + 1);

        // A repeated lookup is a query-cache hit, and a kind filter narrows the answer.
        host.find_symbols(FindSymbolsRequest {
            query: "Widget".to_string(),
            path: None,
            glob: None,
            kind: Some("struct".to_string()),
        })
        .await
        .expect("filtered symbols");
        let filtered = host
            .find_symbols(FindSymbolsRequest {
                query: "Widget".to_string(),
                path: None,
                glob: None,
                kind: Some("struct".to_string()),
            })
            .await
            .expect("cached filtered symbols");
        assert_eq!(filtered["total"], 1, "{filtered}");

        let ts_only = host
            .find_symbols(FindSymbolsRequest {
                query: "App".to_string(),
                path: None,
                glob: Some("*.ts".to_string()),
                kind: None,
            })
            .await
            .expect("glob symbols");
        assert_eq!(ts_only["total"], 1, "{ts_only}");
        assert_eq!(ts_only["symbols"][0]["path"], "src/app.ts");

        // The lib.rs text loaded while outlining stays resident for a later readFile.
        let (hits, _) = host.meter.cache_counts();
        host.read_file(ReadFileRequest {
            path: "src/lib.rs".to_string(),
            start_line: None,
            end_line: None,
        })
        .await
        .expect("read after find");
        assert_eq!(host.meter.cache_counts().0, hits + 1);
    }

    #[test]
    fn split_patch_sections_separates_files_with_and_without_git_headers() {
        let patch = "\
diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,2 +1,3 @@
 line one
+inserted
 line two
diff --git a/src/b.rs b/src/b.rs
--- a/src/b.rs
+++ b/src/b.rs
@@ -1 +1 @@
-old b
+new b
";
        let sections = split_patch_sections(patch);
        assert_eq!(sections.len(), 2, "{sections:?}");
        assert_eq!(sections[0].target.as_deref(), Some("src/a.rs"));
        assert_eq!(sections[1].target.as_deref(), Some("src/b.rs"));
        assert!(!sections[1].creates_file);
    }

    #[test]
    fn split_patch_sections_handles_multiple_files_without_git_headers() {
        // A removed line whose content starts with `--` must not be mistaken for a file header:
        // the `@@` counts say when the first hunk ends.
        let patch = "\
--- a/one.txt
+++ b/one.txt
@@ -1,2 +1,2 @@
 keep
--- removed-looking
+replacement
--- a/two.txt
+++ b/two.txt
@@ -1 +1,2 @@
 two
+more
";
        let sections = split_patch_sections(patch);
        assert_eq!(sections.len(), 2, "{sections:?}");
        assert_eq!(sections[0].target.as_deref(), Some("one.txt"));
        assert_eq!(sections[1].target.as_deref(), Some("two.txt"));
    }

    #[test]
    fn split_patch_sections_marks_creations_and_keeps_headerless_patches_whole() {
        let created =
            split_patch_sections("--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1 @@\n+fn new() {}\n");
        assert_eq!(created.len(), 1);
        assert!(created[0].creates_file);
        assert_eq!(created[0].target.as_deref(), Some("src/new.rs"));

        let headerless = split_patch_sections("+first\n+second\n");
        assert_eq!(headerless.len(), 1);
        assert!(headerless[0].target.is_none());

        let deletion = split_patch_sections("--- a/gone.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n");
        assert_eq!(deletion.len(), 1);
        assert!(deletion[0].deletes_file);
        assert_eq!(deletion[0].target.as_deref(), Some("gone.rs"));
    }

    #[test]
    fn line_at_handles_offsets_inside_multibyte_chars() {
        // \u{3002} is a 3-byte UTF-8 character; offsets inside it are not char boundaries.
        let text = "a\u{3002}\nb\u{3002}\n";
        assert_eq!(line_at(text, 0), 1);
        assert_eq!(line_at(text, 2), 1);
        assert_eq!(line_at(text, 3), 1);
        assert_eq!(line_at(text, 4), 1);
        assert_eq!(line_at(text, 5), 2);
        assert_eq!(line_at(text, 7), 2);
        assert_eq!(line_at(text, 9), 2);
        assert_eq!(line_at(text, text.len()), 3);
        assert_eq!(line_at(text, text.len() + 100), 3);
    }

    #[test]
    fn byte_span_to_range_handles_spans_ending_on_multibyte_chars() {
        // Single-line span ending on a multi-byte character.
        let single = "alpha\u{3002}\nbeta\n";
        let single_end = "alpha".len() + "\u{3002}".len();
        assert_eq!(
            byte_span_to_range(single, 0, single_end),
            ChangeRange {
                start_line: 1,
                end_line: 1
            }
        );
        assert_eq!(
            byte_span_to_range(single, "alpha".len(), single_end),
            ChangeRange {
                start_line: 1,
                end_line: 1
            }
        );

        // Multi-line span ending on a multi-byte character on the second line.
        let multi = "one\ntwo\u{3002}\nthree\n";
        let multi_end = "one\ntwo".len() + "\u{3002}".len();
        assert_eq!(
            byte_span_to_range(multi, 0, multi_end),
            ChangeRange {
                start_line: 1,
                end_line: 2
            }
        );
        assert_eq!(
            byte_span_to_range(multi, "one\n".len(), multi_end),
            ChangeRange {
                start_line: 2,
                end_line: 2
            }
        );
    }
    #[test]
    fn apply_edit_operations_are_sequential_anchored_and_all_or_nothing() {
        let original = "alpha\nbeta\ngamma\nbeta\n";
        let edits = vec![
            EditOperation {
                old_text: "beta".to_string(),
                new_text: "BETA".to_string(),
                replace_all: false,
                expected_line: Some(4),
            },
            EditOperation {
                old_text: "BETA".to_string(),
                new_text: "delta".to_string(),
                replace_all: false,
                expected_line: None,
            },
        ];
        let (updated, replacements, ranges) =
            apply_edit_operations(original, &edits, "f").expect("edits apply");
        assert_eq!(updated, "alpha\nbeta\ngamma\ndelta\n");
        assert_eq!(replacements, 2);
        // Both edits ended on line 4 of the final text.
        assert_eq!(
            ranges,
            vec![
                ChangeRange {
                    start_line: 4,
                    end_line: 4
                },
                ChangeRange {
                    start_line: 4,
                    end_line: 4
                }
            ]
        );

        // A wrong anchor names the lines the oldText actually starts on.
        let err = apply_edit_operations(
            original,
            &[EditOperation {
                old_text: "beta".to_string(),
                new_text: "x".to_string(),
                replace_all: false,
                expected_line: Some(3),
            }],
            "f",
        )
        .expect_err("anchor mismatch");
        assert!(err.to_string().contains("expectedLine 3"), "{err}");

        // A failing later edit aborts the whole batch; nothing is returned for a partial apply.
        let err = apply_edit_operations(
            original,
            &[
                EditOperation {
                    old_text: "alpha".to_string(),
                    new_text: "ALPHA".to_string(),
                    replace_all: false,
                    expected_line: None,
                },
                EditOperation {
                    old_text: "missing".to_string(),
                    new_text: "x".to_string(),
                    replace_all: false,
                    expected_line: None,
                },
            ],
            "f",
        )
        .expect_err("second edit missing");
        assert!(err.to_string().contains("edit 2"), "{err}");
    }

    #[tokio::test]
    async fn broker_host_tools_read_files_reads_each_file_once_for_many_ranges() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(ws.path().join("src/a.txt"), "one\ntwo\nthree\n").expect("a");
        std::fs::write(ws.path().join("src/b.txt"), "bee\n").expect("b");
        let host = test_host_tools(ws.path(), spills.path());

        let first = host
            .read_files(ReadFilesRequest {
                requests: vec![
                    ReadFileRequest {
                        path: "src/a.txt".to_string(),
                        start_line: Some(2),
                        end_line: Some(3),
                    },
                    ReadFileRequest {
                        path: "src/b.txt".to_string(),
                        start_line: None,
                        end_line: None,
                    },
                    ReadFileRequest {
                        path: "src/a.txt".to_string(),
                        start_line: Some(1),
                        end_line: Some(1),
                    },
                ],
            })
            .await
            .expect("batch read");
        assert_eq!(first["total"], 3);
        assert_eq!(first["reads"][0]["content"], "two\nthree");
        assert_eq!(first["reads"][1]["content"], "bee");
        assert_eq!(first["reads"][2]["content"], "one");
        // Two distinct files were read once each, despite three requested ranges.
        assert_eq!(host.meter.cache_counts(), (0, 2));

        // A second batch for the same files is served entirely from the whole-file cache.
        host.read_files(ReadFilesRequest {
            requests: vec![ReadFileRequest {
                path: "src/a.txt".to_string(),
                start_line: Some(3),
                end_line: Some(3),
            }],
        })
        .await
        .expect("cached read");
        assert_eq!(host.meter.cache_counts(), (1, 2));
    }

    #[tokio::test]
    async fn missing_read_targets_answer_not_found_with_filtered_suggestions() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(ws.path().join("src/lib.rs"), "pub fn answer() {}\n").expect("lib");
        std::fs::write(ws.path().join("src/main.rs"), "fn main() {}\n").expect("main");
        std::fs::write(ws.path().join("src/.env"), "SECRET=1\n").expect("env");
        std::os::unix::fs::symlink("lib.rs", ws.path().join("src/link.rs")).expect("symlink");
        let host = test_host_tools(ws.path(), spills.path());

        let suggestions = |value: &Value| -> Vec<String> {
            value["suggestions"]
                .as_array()
                .expect("suggestions")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        };

        let read = host
            .read_file(ReadFileRequest {
                path: "src/lib.rsx".to_string(),
                start_line: None,
                end_line: None,
            })
            .await
            .expect("a missing file is a result, not an error");
        assert_eq!(read["notFound"], "src/lib.rsx", "{read}");
        let names = suggestions(&read);
        assert!(names.contains(&"src/lib.rs".to_string()), "{read}");
        assert!(
            !names.iter().any(|name| name.contains(".env")),
            "sensitive entries must never be suggested: {read}"
        );
        assert!(
            !names.iter().any(|name| name.contains("link.rs")),
            "symlinks must never be suggested: {read}"
        );

        // One missing file only marks that item; the rest of the batch reads normally.
        let batch = host
            .read_files(ReadFilesRequest {
                requests: vec![
                    ReadFileRequest {
                        path: "src/lib.rs".to_string(),
                        start_line: None,
                        end_line: None,
                    },
                    ReadFileRequest {
                        path: "src/missing.rs".to_string(),
                        start_line: None,
                        end_line: None,
                    },
                ],
            })
            .await
            .expect("batch read");
        assert_eq!(batch["reads"][0]["content"], "pub fn answer() {}");
        assert_eq!(batch["reads"][1]["notFound"], "src/missing.rs", "{batch}");

        let search = host
            .search_text(SearchTextRequest {
                query: "fn".to_string(),
                path: Some("src/nope".to_string()),
                glob: None,
                max_results: None,
                context_lines: None,
                files_only: false,
                case_sensitive: false,
                multiline: false,
            })
            .await
            .expect("missing search root");
        assert_eq!(search["notFound"], "src/nope", "{search}");
        assert!(!suggestions(&search).is_empty(), "{search}");

        let listed = host
            .list_files(ListFilesRequest {
                path: Some("src/nope".to_string()),
                glob: None,
                max_results: None,
                include_ignored: false,
            })
            .await
            .expect("missing list root");
        assert_eq!(listed["notFound"], "src/nope", "{listed}");

        let symbols = host
            .find_symbols(FindSymbolsRequest {
                query: "answer".to_string(),
                path: Some("src/nope".to_string()),
                glob: None,
                kind: None,
            })
            .await
            .expect("missing symbol root");
        assert_eq!(symbols["notFound"], "src/nope", "{symbols}");

        // Out-of-scope and sensitive paths keep their policy error and are never reported as
        // notFound with suggestions.
        for path in ["../outside.rs", ".env.missing"] {
            let err = host
                .read_file(ReadFileRequest {
                    path: path.to_string(),
                    start_line: None,
                    end_line: None,
                })
                .await
                .expect_err(path);
            assert!(matches!(err, CodeModeError::Core(_)), "{path}: {err:?}");
            assert!(!err.to_string().contains("notFound"), "{path}: {err}");
        }
    }

    #[tokio::test]
    async fn search_text_on_a_missing_path_answers_with_empty_result_arrays() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(ws.path().join("src/lib.rs"), "pub fn answer() {}\n").expect("lib");
        let host = test_host_tools(ws.path(), spills.path());
        let search = |files_only: bool| SearchTextRequest {
            query: "fn".to_string(),
            path: Some("src/nope".to_string()),
            glob: None,
            max_results: None,
            context_lines: None,
            files_only,
            case_sensitive: false,
            multiline: false,
        };

        // A caller that maps over the hits must not trip on a missing property.
        let hits = host
            .search_text(search(false))
            .await
            .expect("missing search root");
        assert_eq!(hits["notFound"], "src/nope", "{hits}");
        assert_eq!(hits["hits"], json!([]), "{hits}");
        assert_eq!(hits["total"], 0, "{hits}");
        assert_eq!(hits["truncated"], false, "{hits}");
        assert!(
            !hits["suggestions"]
                .as_array()
                .expect("suggestions")
                .is_empty(),
            "{hits}"
        );

        // A filesOnly search answers with an empty `files` array for the same reason.
        let listed = host
            .search_text(search(true))
            .await
            .expect("missing filesOnly search root");
        assert_eq!(listed["notFound"], "src/nope", "{listed}");
        assert_eq!(listed["files"], json!([]), "{listed}");
        assert_eq!(listed["total"], 0, "{listed}");
        assert_eq!(listed["truncated"], false, "{listed}");
    }

    #[tokio::test]
    async fn segmented_reads_page_forward_while_a_repeated_range_is_blocked() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        let lines: String = (1..=300).map(|line| format!("line {line}\n")).collect();
        std::fs::write(ws.path().join("src/many.txt"), lines).expect("many lines");
        let spill: String = (1..=600)
            .map(|line| format!("spill-line-{line}\n"))
            .collect();
        std::fs::write(spills.path().join("0003-exec.txt"), spill).expect("spill");
        let host = test_host_tools(ws.path(), spills.path());
        let read = |start: usize, end: usize| ReadFileRequest {
            path: "src/many.txt".to_string(),
            start_line: Some(start),
            end_line: Some(end),
        };

        // Consecutive segments of one file add new lines every time, so none of them may be
        // mistaken for repeated exploration.
        for (start, end, first_line) in [
            (1, 60, "line 1\n"),
            (120, 200, "line 120\n"),
            (240, 300, "line 240\n"),
        ] {
            let segment = host
                .read_file(read(start, end))
                .await
                .unwrap_or_else(|err| panic!("segment {start}..{end} must not be blocked: {err}"));
            assert!(
                segment["content"]
                    .as_str()
                    .expect("content")
                    .starts_with(first_line),
                "{segment}"
            );
            assert!(segment.get("explorationHint").is_none(), "{segment}");
        }

        // Reading the segment that was already returned is a repeat: hinted, then blocked.
        for _ in 0..2 {
            let hinted = host
                .read_file(read(1, 60))
                .await
                .expect("a repeat read is still served with a hint");
            assert!(hinted["explorationHint"].is_string(), "{hinted}");
        }
        let blocked = host
            .read_file(read(1, 60))
            .await
            .expect_err("the fourth call for the same lines must be blocked");
        assert!(
            blocked.to_string().contains("Repeated exploration"),
            "{blocked}"
        );

        // A spill page is clamped to the per-read line budget, so the page that came back is
        // what counts: the untouched next page is never a repeat of the first one.
        let first_page = host
            .read_spill(read_spill_req(
                "0003-exec.txt",
                None,
                None,
                None,
                SpillSearch::default(),
            ))
            .await
            .expect("first spill page");
        assert_eq!(first_page["startLine"], 1, "{first_page}");
        assert_eq!(first_page["endLine"], 200, "{first_page}");
        assert!(first_page.get("explorationHint").is_none(), "{first_page}");

        for (start, end) in [(201, 400), (401, 600)] {
            let page = host
                .read_spill(read_spill_req(
                    "0003-exec.txt",
                    Some(start),
                    None,
                    None,
                    SpillSearch::default(),
                ))
                .await
                .unwrap_or_else(|err| {
                    panic!("spill page from line {start} must not be blocked: {err}")
                });
            assert_eq!(page["startLine"], start, "{page}");
            assert_eq!(page["endLine"], end, "{page}");
            assert!(page.get("explorationHint").is_none(), "{page}");
        }

        // Re-reading a delivered page is a repeat: hinted, then blocked.
        for _ in 0..2 {
            let hinted = host
                .read_spill(read_spill_req(
                    "0003-exec.txt",
                    Some(201),
                    None,
                    None,
                    SpillSearch::default(),
                ))
                .await
                .expect("a repeat spill page is still served with a hint");
            assert!(hinted["explorationHint"].is_string(), "{hinted}");
        }
        let blocked = host
            .read_spill(read_spill_req(
                "0003-exec.txt",
                Some(201),
                None,
                None,
                SpillSearch::default(),
            ))
            .await
            .expect_err("the fourth call for the same spill page must be blocked");
        assert!(
            blocked.to_string().contains("Repeated exploration"),
            "{blocked}"
        );
    }

    #[tokio::test]
    async fn mutating_tools_report_change_line_ranges_and_bounded_previews() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(
            ws.path().join("src/lib.rs"),
            "line1\nline2\nline3\nline4\nline5\n",
        )
        .expect("lib");
        std::fs::write(ws.path().join("src/a.rs"), "one\ntwo\n").expect("a");
        std::fs::write(ws.path().join("src/b.rs"), "bee\n").expect("b");
        let host = test_host_tools(ws.path(), spills.path());

        // Two edits in one call: each reports its range in the final text, so the second edit
        // sits one line lower than it would before the first inserted a line.
        let edited = host
            .edit_file(EditFileRequest {
                path: "src/lib.rs".to_string(),
                old_text: String::new(),
                new_text: String::new(),
                replace_all: false,
                expected_line: None,
                edits: Some(vec![
                    EditOperation {
                        old_text: "line2".to_string(),
                        new_text: "LINE2\nEXTRA".to_string(),
                        replace_all: false,
                        expected_line: None,
                    },
                    EditOperation {
                        old_text: "line5".to_string(),
                        new_text: "LINE5".to_string(),
                        replace_all: false,
                        expected_line: None,
                    },
                ]),
            })
            .await
            .expect("multi edit");
        let changes = edited["changes"].as_array().expect("changes");
        assert_eq!(changes.len(), 2, "{edited}");
        assert_eq!(changes[0]["startLine"], 2, "{edited}");
        assert_eq!(changes[0]["endLine"], 3, "{edited}");
        assert_eq!(changes[1]["startLine"], 6, "{edited}");
        assert_eq!(changes[1]["endLine"], 6, "{edited}");
        assert!(
            changes[0]["changed"]
                .as_array()
                .is_some_and(|l| !l.is_empty()),
            "{edited}"
        );

        // A multi-file patch reports one entry per file, each with its own path and range.
        let patch = "\
--- a/src/a.rs
+++ b/src/a.rs
@@ -1 +1,2 @@
 one
+alpha
--- a/src/b.rs
+++ b/src/b.rs
@@ -1 +1 @@
-bee
+BEE
";
        let applied = host
            .apply_patch(ApplyPatchRequest {
                path: String::new(),
                patch: patch.to_string(),
            })
            .await
            .expect("multi-file patch");
        let changes = applied["changes"].as_array().expect("changes");
        assert_eq!(changes.len(), 2, "{applied}");
        assert_eq!(changes[0]["path"], "src/a.rs", "{applied}");
        assert_eq!(changes[0]["startLine"], 1, "{applied}");
        assert_eq!(changes[0]["endLine"], 2, "{applied}");
        assert_eq!(changes[1]["path"], "src/b.rs", "{applied}");

        let written = host
            .write_file(WriteFileRequest {
                path: "src/new.rs".to_string(),
                content: "a\nb\nc\n".to_string(),
            })
            .await
            .expect("write file");
        assert_eq!(written["changes"][0]["startLine"], 1, "{written}");
        assert_eq!(written["changes"][0]["endLine"], 3, "{written}");
        assert!(
            written["changes"][0]["changed"]
                .as_array()
                .is_some_and(|lines| lines == &vec![json!("a"), json!("b")]),
            "{written}"
        );
    }

    #[tokio::test]
    async fn broker_host_tools_apply_patch_writes_several_files_atomically() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(ws.path().join("src/a.rs"), "one\n").expect("a");
        std::fs::write(ws.path().join("src/b.rs"), "two\n").expect("b");
        let host = test_host_tools(ws.path(), spills.path());

        let patch = "\
--- a/src/a.rs
+++ b/src/a.rs
@@ -1 +1,2 @@
 one
+alpha
--- a/src/b.rs
+++ b/src/b.rs
@@ -1 +1 @@
-two
+beta
";
        let applied = host
            .apply_patch(ApplyPatchRequest {
                path: String::new(),
                patch: patch.to_string(),
            })
            .await
            .expect("multi-file patch");
        assert_eq!(applied["total"], 2);
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/a.rs")).expect("a"),
            "one\nalpha\n"
        );
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/b.rs")).expect("b"),
            "beta\n"
        );

        // A section that cannot apply leaves every file untouched: the patch is computed in
        // memory and only written when all sections succeed.
        let bad = "\
--- a/src/a.rs
+++ b/src/a.rs
@@ -1 +1,2 @@
 one
+more
--- a/src/b.rs
+++ b/src/b.rs
@@ -1 +1 @@
-not there
+nope
";
        host.apply_patch(ApplyPatchRequest {
            path: String::new(),
            patch: bad.to_string(),
        })
        .await
        .expect_err("second section mismatches");
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/a.rs")).expect("a"),
            "one\nalpha\n",
            "the first file must not be written when a later section fails"
        );
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/b.rs")).expect("b"),
            "beta\n"
        );
    }

    #[test]
    fn diff_sections_from_sensitive_paths_are_dropped_whole() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1 +1 @@
-a
+b
diff --git a/.env b/public.txt
similarity index 100%
rename from .env
rename to public.txt
diff --git a/notes.md b/notes.md
--- a/notes.md
+++ b/notes.md
@@ -1 +1 @@
-x
+y
";
        let (kept, dropped, files) = filter_diff_sections(diff, |path| path == ".env");
        assert_eq!(dropped, 1, "the rename out of .env must be dropped whole");
        assert_eq!(
            files,
            vec!["src/lib.rs".to_string(), "notes.md".to_string()]
        );
        assert!(kept.contains("src/lib.rs"), "{kept}");
        assert!(kept.contains("notes.md"), "{kept}");
        assert!(!kept.contains(".env"), "{kept}");
        assert!(!kept.contains("public.txt"), "{kept}");
    }

    #[test]
    fn ambiguous_diff_headers_are_dropped_instead_of_guessed() {
        // Two ` b/` occurrences: either side could contain the separator.
        let diff = "diff --git a/x b/y b/z\n--- a/x\n+++ b/y b/z\n@@ -1 +1 @@\n-a\n+b\n";
        let (kept, dropped, files) = filter_diff_sections(diff, |_| false);
        assert_eq!(dropped, 1);
        assert!(kept.is_empty(), "{kept}");
        assert!(files.is_empty());

        // A C-quoted path is decoded before the sensitivity check.
        let diff = "diff --git \"a/tab\\tname.rs\" \"b/tab\\tname.rs\"\n--- \"a/tab\\tname.rs\"\n+++ \"b/tab\\tname.rs\"\n@@ -1 +1 @@\n-a\n+b\n";
        let (_, dropped, _) = filter_diff_sections(diff, |path| path == "tab\tname.rs");
        assert_eq!(dropped, 1, "the decoded quoted path must be checked");
    }

    fn git_test_run(ws: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(["-C", &ws.to_string_lossy(), "-c", "core.autocrlf=false"])
            .args(args)
            .env("GIT_AUTHOR_NAME", "Git Show Test")
            .env("GIT_AUTHOR_EMAIL", "gitshow@example.invalid")
            .env("GIT_COMMITTER_NAME", "Git Show Test")
            .env("GIT_COMMITTER_EMAIL", "gitshow@example.invalid")
            .output()
            .expect("git must be available for gitShow tests");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_git_repo(ws: &Path) {
        git_test_run(ws, &["init", "-q", "-b", "main"]);
    }

    fn commit_git_file(ws: &Path, rel: &str, content: &str, message: &str) {
        let full = ws.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("parent dir");
        }
        std::fs::write(&full, content).expect("write fixture");
        git_test_run(ws, &["add", "--", rel]);
        git_test_run(ws, &["commit", "-q", "-m", message]);
    }

    #[tokio::test]
    async fn git_show_commit_mode_returns_metadata_diff_and_filters_sensitive_files() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        init_git_repo(ws.path());
        commit_git_file(
            ws.path(),
            "src/main.rs",
            "fn main() {}\nline two\n",
            "initial import",
        );
        // Second commit touches a normal file and a sensitive file; the sensitive section
        // must disappear whole and be counted, the normal one must survive with its diff.
        std::fs::write(
            ws.path().join("src/main.rs"),
            "fn main() {}\nline two changed\n",
        )
        .expect("edit main");
        std::fs::write(ws.path().join(".env"), "SECRET=hunter2\n").expect("env fixture");
        git_test_run(ws.path(), &["add", "--", "src/main.rs", ".env"]);
        git_test_run(
            ws.path(),
            &["commit", "-q", "-m", "second change", "-m", "body line one"],
        );

        let host = test_host_tools(ws.path(), spills.path());
        let value = host
            .git_show(GitShowRequest {
                rev: "HEAD".to_string(),
                path: None,
                start_line: None,
                end_line: None,
            })
            .await
            .expect("gitShow commit mode");
        assert_eq!(value["mode"], "commit", "{value}");
        assert_eq!(value["subject"], "second change", "{value}");
        assert!(
            value["body"]
                .as_str()
                .expect("body")
                .contains("body line one"),
            "{value}"
        );
        assert_eq!(value["author"], "Git Show Test", "{value}");
        assert_eq!(value["hash"].as_str().expect("hash").len(), 40, "{value}");
        assert!(
            !value["shortHash"].as_str().expect("shortHash").is_empty(),
            "{value}"
        );
        assert!(!value["date"].as_str().expect("date").is_empty(), "{value}");
        assert_eq!(value["files"], json!(["src/main.rs"]), "{value}");
        assert_eq!(value["total"], 1, "{value}");
        assert_eq!(value["filteredSensitive"], 1, "{value}");
        let diff = value["diff"].as_str().expect("diff");
        assert!(diff.contains("line two changed"), "{diff}");
        assert!(!diff.contains("hunter2"), "{diff}");
        assert!(!diff.contains(".env"), "{diff}");
        assert_eq!(value["truncated"], false, "{value}");
    }

    #[tokio::test]
    async fn git_show_file_mode_reads_historical_lines_and_uses_read_cache() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        init_git_repo(ws.path());
        commit_git_file(
            ws.path(),
            "old.txt",
            "alpha\nbeta\ngamma\ndelta\n",
            "add old",
        );
        commit_git_file(
            ws.path(),
            "old.txt",
            "alpha\nBETA\ngamma\ndelta\n",
            "change beta",
        );
        // Deleted from the working tree afterwards: the historical blob must still be readable.
        std::fs::remove_file(ws.path().join("old.txt")).expect("delete old");

        let host = test_host_tools(ws.path(), spills.path());
        let req = GitShowRequest {
            rev: "HEAD~1".to_string(),
            path: Some("old.txt".to_string()),
            start_line: Some(2),
            end_line: Some(3),
        };
        let value = host.git_show(req.clone()).await.expect("gitShow file mode");
        assert_eq!(value["mode"], "file", "{value}");
        assert_eq!(value["path"], "old.txt", "{value}");
        assert_eq!(value["startLine"], 2, "{value}");
        assert_eq!(value["endLine"], 3, "{value}");
        assert_eq!(value["totalLines"], 4, "{value}");
        assert_eq!(value["content"], "beta\ngamma", "{value}");
        assert_eq!(
            value["commitSha"].as_str().expect("sha").len(),
            40,
            "{value}"
        );
        assert_eq!(value["truncated"], false, "{value}");

        // The identical second call is served from the read cache.
        let (_, misses_before) = host.meter.cache_counts();
        let mut again = host.git_show(req).await.expect("cached gitShow");
        // The repeat call is the same exploration target, so the guard attaches a hint;
        // the cached payload itself must be byte-identical underneath it.
        again
            .as_object_mut()
            .expect("object")
            .remove("explorationHint");
        assert_eq!(again, value, "cached result must be identical");
        let (hits_after, _) = host.meter.cache_counts();
        assert!(
            hits_after >= 1,
            "expected a read-cache hit, hits={hits_after} misses_before={misses_before}"
        );
    }

    #[tokio::test]
    async fn git_show_file_mode_rejects_sensitive_missing_dirs_symlinks_and_outside_paths() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        init_git_repo(ws.path());
        commit_git_file(ws.path(), "src/main.rs", "fn main() {}\n", "initial");
        commit_git_file(ws.path(), ".env", "SECRET=x\n", "add env");

        let host = test_host_tools(ws.path(), spills.path());
        let show = |rev: &str, path: &str| GitShowRequest {
            rev: rev.to_string(),
            path: Some(path.to_string()),
            start_line: None,
            end_line: None,
        };

        // Sensitive historical paths never reach the tree lookup.
        let err = host
            .git_show(show("HEAD", ".env"))
            .await
            .expect_err("sensitive path");
        assert!(matches!(err, CodeModeError::Core(_)), "{err:?}");

        // A path that does not exist at the revision is a plain error, not a listing.
        let err = host
            .git_show(show("HEAD", "missing.txt"))
            .await
            .expect_err("missing path");
        assert!(err.to_string().contains("does not exist"), "{err}");

        // A directory is not a regular file blob.
        let err = host
            .git_show(show("HEAD", "src"))
            .await
            .expect_err("directory path");
        assert!(err.to_string().contains("not a regular file"), "{err}");

        // Object-spec revisions are refused before any git invocation.
        let err = host
            .git_show(show("HEAD:.env", "src/main.rs"))
            .await
            .expect_err("object spec");
        assert!(err.to_string().contains("must not contain ':'"), "{err}");

        // A path outside the workspace is denied even in file mode.
        let err = host
            .git_show(show("HEAD", "../escape.txt"))
            .await
            .expect_err("outside path");
        assert!(!err.to_string().is_empty(), "{err}");

        // A historical symlink is refused by mode, never followed into its target. The
        // working-tree link is removed first so the call reaches the tree lookup (a live
        // in-workspace symlink would be canonicalized onto its target by check_read).
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("src/main.rs", ws.path().join("link.txt")).expect("symlink");
            git_test_run(ws.path(), &["add", "--", "link.txt"]);
            git_test_run(ws.path(), &["commit", "-q", "-m", "add symlink"]);
            std::fs::remove_file(ws.path().join("link.txt")).expect("remove live symlink");
            let err = host
                .git_show(show("HEAD", "link.txt"))
                .await
                .expect_err("symlink blob");
            assert!(err.to_string().contains("not a regular file"), "{err}");
        }
    }

    #[tokio::test]
    async fn git_show_file_mode_rejects_paths_under_extra_read_roots() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        let extra = tempdir().expect("extra");
        init_git_repo(ws.path());
        commit_git_file(ws.path(), "src/main.rs", "fn main() {}\n", "initial");
        let extra_file = extra.path().join("note.txt");
        std::fs::write(&extra_file, "outside\n").expect("extra fixture");

        // A host whose policy additionally allows reading the extra root: `check_read`
        // passes, but historical reads must still refuse paths outside the workspace.
        let mut host = test_host_tools(ws.path(), spills.path());
        host.policy = Arc::new(
            PolicyEngine::new(PolicyConfig {
                profile: PolicyProfile::Editor,
                worktree_root: ws.path().to_path_buf(),
                scope_paths: vec!["**".to_string()],
                session_temp_dir: Some(spills.path().to_path_buf()),
                allow_in_place: true,
                network_access: workbee_core::NetworkAccess::Deny,
                presets: workbee_core::PresetsConfig::default(),
                mcp_allowlist: std::collections::BTreeSet::new(),
                extra_read_roots: vec![extra.path().to_path_buf()],
                extra_sensitive_patterns: Vec::new(),
                allow_sensitive_patterns: Vec::new(),
                allow_publish_pr: true,
            })
            .expect("extra-root policy"),
        );
        // Sanity: the path is readable through the extra root...
        host.policy
            .check_read(&extra_file)
            .expect("extra-root path passes check_read");
        // ...but gitShow historical reads are pinned to the workspace tree.
        let err = host
            .git_show(GitShowRequest {
                rev: "HEAD".to_string(),
                path: Some(extra_file.to_string_lossy().into_owned()),
                start_line: None,
                end_line: None,
            })
            .await
            .expect_err("extra-root historical path");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");
    }

    fn git_restore_req(path: &str) -> GitRestoreRequest {
        GitRestoreRequest {
            path: path.to_string(),
            source: None,
        }
    }

    #[tokio::test]
    async fn git_restore_restores_modified_and_deleted_files_and_invalidates_cache() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        init_git_repo(ws.path());
        commit_git_file(
            ws.path(),
            "src/restore.rs",
            "fn restored() {}\nline two\n",
            "add restore target",
        );
        commit_git_file(ws.path(), "deep/nested/file.txt", "nested\n", "add nested");

        let host = test_host_tools(ws.path(), spills.path());
        // Warm the read cache before mutating, so the post-restore read must miss it.
        let _ = host
            .read_file(ReadFileRequest {
                path: "src/restore.rs".to_string(),
                start_line: None,
                end_line: None,
            })
            .await
            .expect("warm cache");

        std::fs::write(ws.path().join("src/restore.rs"), "broken\n").expect("break");
        let value = host
            .git_restore(git_restore_req("src/restore.rs"))
            .await
            .expect("restore modified file");
        assert_eq!(value["path"], "src/restore.rs", "{value}");
        assert_eq!(value["source"], "HEAD", "{value}");
        assert_eq!(value["restored"], true, "{value}");
        assert_eq!(value["created"], false, "{value}");
        assert_eq!(
            value["bytes"],
            "fn restored() {}\nline two\n".len(),
            "{value}"
        );
        assert_eq!(
            value["commitSha"].as_str().expect("sha").len(),
            40,
            "{value}"
        );
        assert!(
            !value["changes"].as_array().expect("changes").is_empty(),
            "{value}"
        );
        assert!(
            value["oldText"]
                .as_str()
                .expect("oldText")
                .contains("broken"),
            "{value}"
        );
        assert!(
            value["newText"]
                .as_str()
                .expect("newText")
                .contains("fn restored() {}"),
            "{value}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/restore.rs")).expect("read back"),
            "fn restored() {}\nline two\n"
        );

        // The cache entry for the restored path is gone, so the next read is a fresh load.
        let (_, misses_before) = host.meter.cache_counts();
        let reread = host
            .read_file(ReadFileRequest {
                path: "src/restore.rs".to_string(),
                start_line: None,
                end_line: None,
            })
            .await
            .expect("reread restored file");
        assert_eq!(reread["content"], "fn restored() {}\nline two", "{reread}");
        let (_, misses_after) = host.meter.cache_counts();
        assert!(
            misses_after > misses_before,
            "restore must invalidate the read cache (before={misses_before} after={misses_after})"
        );

        // Deleted file, including its parent directories, comes back.
        std::fs::remove_dir_all(ws.path().join("deep")).expect("remove nested dir");
        let recreated = host
            .git_restore(git_restore_req("deep/nested/file.txt"))
            .await
            .expect("restore deleted file");
        assert_eq!(recreated["created"], true, "{recreated}");
        assert_eq!(recreated["path"], "deep/nested/file.txt", "{recreated}");
        assert_eq!(
            std::fs::read_to_string(ws.path().join("deep/nested/file.txt")).expect("nested back"),
            "nested\n"
        );
    }

    #[tokio::test]
    async fn git_restore_restores_from_a_historical_source() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        init_git_repo(ws.path());
        commit_git_file(ws.path(), "old.txt", "first\n", "first version");
        commit_git_file(ws.path(), "old.txt", "second\n", "second version");
        let first_sha = {
            let output = std::process::Command::new("git")
                .args(["-C", &ws.path().to_string_lossy(), "rev-parse", "HEAD~1"])
                .output()
                .expect("rev-parse first");
            String::from_utf8(output.stdout)
                .expect("utf8")
                .trim()
                .to_string()
        };

        let host = test_host_tools(ws.path(), spills.path());
        std::fs::write(ws.path().join("old.txt"), "second\n").expect("worktree copy");
        let value = host
            .git_restore(GitRestoreRequest {
                path: "old.txt".to_string(),
                source: Some("HEAD~1".to_string()),
            })
            .await
            .expect("restore from HEAD~1");
        assert_eq!(value["source"], "HEAD~1", "{value}");
        assert_eq!(value["commitSha"], first_sha, "{value}");
        assert_eq!(
            std::fs::read_to_string(ws.path().join("old.txt")).expect("read back"),
            "first\n"
        );

        // An object-spec source is refused before any git call.
        let err = host
            .git_restore(GitRestoreRequest {
                path: "old.txt".to_string(),
                source: Some("HEAD:old.txt".to_string()),
            })
            .await
            .expect_err("object-spec source");
        assert!(err.to_string().contains("must not contain ':'"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_restore_preserves_the_executable_bit_from_mode_100755() {
        use std::os::unix::fs::PermissionsExt;

        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        init_git_repo(ws.path());
        let script = ws.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\necho hi\n").expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod +x");
        git_test_run(ws.path(), &["add", "--", "run.sh"]);
        git_test_run(ws.path(), &["commit", "-q", "-m", "add script"]);

        let host = test_host_tools(ws.path(), spills.path());
        std::fs::write(&script, "broken\n").expect("break script");
        let value = host
            .git_restore(git_restore_req("run.sh"))
            .await
            .expect("restore executable");
        assert_eq!(value["restored"], true, "{value}");
        let mode = std::fs::metadata(&script)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755, "mode was {mode:o}");
        assert_eq!(
            std::fs::read_to_string(&script).expect("read back"),
            "#!/bin/sh\necho hi\n"
        );
    }

    #[tokio::test]
    async fn git_restore_rejects_symlinks_directories_and_untracked_files() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        init_git_repo(ws.path());
        commit_git_file(ws.path(), "target.txt", "tracked\n", "add target");
        commit_git_file(ws.path(), "src/inside.txt", "inside\n", "add inside");

        let host = test_host_tools(ws.path(), spills.path());

        // Untacked file: absent from HEAD, so restore reports the deleteFile path and
        // never removes the file itself.
        std::fs::write(ws.path().join("untracked.txt"), "mine\n").expect("untracked");
        let err = host
            .git_restore(git_restore_req("untracked.txt"))
            .await
            .expect_err("untracked restore");
        assert!(err.to_string().contains("deleteFile"), "{err}");
        assert_eq!(
            std::fs::read_to_string(ws.path().join("untracked.txt")).expect("untouched"),
            "mine\n"
        );

        // A historical directory is not a restorable file.
        let err = host
            .git_restore(git_restore_req("src"))
            .await
            .expect_err("directory restore");
        assert!(err.to_string().contains("not a regular file"), "{err}");

        // A live directory at the target is never replaced.
        let err = host
            .git_restore(git_restore_req("src"))
            .await
            .expect_err("live directory restore");
        assert!(err.to_string().contains("not a regular file"), "{err}");

        #[cfg(unix)]
        {
            // A historical symlink blob (mode 120000) is refused by mode.
            std::os::unix::fs::symlink("target.txt", ws.path().join("link.txt")).expect("symlink");
            git_test_run(ws.path(), &["add", "--", "link.txt"]);
            git_test_run(ws.path(), &["commit", "-q", "-m", "add link"]);
            std::fs::remove_file(ws.path().join("link.txt")).expect("remove live link");
            let err = host
                .git_restore(git_restore_req("link.txt"))
                .await
                .expect_err("historical symlink restore");
            assert!(err.to_string().contains("not a regular file"), "{err}");

            // A live symlink at the target is never overwritten through.
            std::os::unix::fs::symlink("target.txt", ws.path().join("live-link.txt"))
                .expect("live symlink");
            git_test_run(ws.path(), &["add", "--", "live-link.txt"]);
            git_test_run(ws.path(), &["commit", "-q", "-m", "add live link"]);
            let err = host
                .git_restore(git_restore_req("live-link.txt"))
                .await
                .expect_err("live symlink restore");
            assert!(
                err.to_string().contains("symlink") || err.to_string().contains("regular file"),
                "{err}"
            );
            assert_eq!(
                std::fs::read_to_string(ws.path().join("target.txt")).expect("target intact"),
                "tracked\n"
            );
        }
    }

    #[tokio::test]
    async fn git_restore_never_runs_a_mutating_git_command() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        init_git_repo(ws.path());
        commit_git_file(ws.path(), "guarded.txt", "safe\n", "add guarded");

        let host = test_host_tools(ws.path(), spills.path());
        std::fs::write(ws.path().join("guarded.txt"), "broken\n").expect("break");
        let value = host
            .git_restore(git_restore_req("guarded.txt"))
            .await
            .expect("restore guarded file");
        assert_eq!(value["restored"], true, "{value}");
        // The index and HEAD are untouched: a plain status shows only the restored
        // (now clean) file, and HEAD still names the same commit.
        let status = std::process::Command::new("git")
            .args(["-C", &ws.path().to_string_lossy(), "status", "--porcelain"])
            .output()
            .expect("git status");
        let text = String::from_utf8_lossy(&status.stdout).to_string();
        assert!(
            !text.contains("guarded.txt"),
            "restored file must be clean against the index: {text}"
        );
    }

    #[tokio::test]
    async fn git_show_file_mode_bounds_large_content_and_reports_truncation() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        init_git_repo(ws.path());
        let big = "x".repeat(GIT_SHOW_MAX_CONTENT_BYTES + 10 * 1024) + "\n";
        commit_git_file(ws.path(), "big.txt", &big, "add big");

        let host = test_host_tools(ws.path(), spills.path());
        let value = host
            .git_show(GitShowRequest {
                rev: "HEAD".to_string(),
                path: Some("big.txt".to_string()),
                start_line: None,
                end_line: None,
            })
            .await
            .expect("gitShow large file");
        assert_eq!(value["mode"], "file", "{value}");
        assert_eq!(value["truncated"], true, "{value}");
        assert!(
            value["content"].as_str().expect("content").len() <= GIT_SHOW_MAX_CONTENT_BYTES,
            "{value}"
        );
    }
}
