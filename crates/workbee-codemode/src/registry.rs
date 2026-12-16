//! Profile-filtered tool registry and `search_tools` implementation.
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §5:
//! - Only the fixed 2-tool surface (`search_tools` and `execute_code`) is exposed to the LLM.
//! - `search_tools` filters both `tools.*` and `mcp.<server>.<tool>` by active [`PolicyProfile`]
//!   and returns at most [`MAX_SEARCH_RESULTS`] (16) concise TypeScript signatures.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use workbee_core::{McpToolKind, PolicyEngine, PolicyProfile};

use crate::MAX_SEARCH_RESULTS;

/// Namespace filter accepted by `search_tools`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolNamespace {
    Tools,
    Mcp,
}

/// Built-in host tools under the `tools.*` namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinTool {
    ReadFile,
    ReadFiles,
    SearchText,
    GetOutline,
    FindSymbols,
    ListFiles,
    ReadSkill,
    ReadSpill,
    GitStatus,
    GitDiff,
    GitLog,
    GitShow,
    GitRestore,
    ApplyPatch,
    EditFile,
    WriteFile,
    DeleteFile,
    MoveFile,
    RunPreset,
    PublishPr,
    Diagnostics,
}

impl BuiltinTool {
    /// All 21 built-in tools in deterministic order.
    pub const ALL: [BuiltinTool; 21] = [
        BuiltinTool::ReadFile,
        BuiltinTool::ReadFiles,
        BuiltinTool::SearchText,
        BuiltinTool::GetOutline,
        BuiltinTool::FindSymbols,
        BuiltinTool::ListFiles,
        BuiltinTool::ReadSkill,
        BuiltinTool::ReadSpill,
        BuiltinTool::GitStatus,
        BuiltinTool::GitDiff,
        BuiltinTool::GitLog,
        BuiltinTool::GitShow,
        BuiltinTool::GitRestore,
        BuiltinTool::ApplyPatch,
        BuiltinTool::EditFile,
        BuiltinTool::WriteFile,
        BuiltinTool::DeleteFile,
        BuiltinTool::MoveFile,
        BuiltinTool::RunPreset,
        BuiltinTool::PublishPr,
        BuiltinTool::Diagnostics,
    ];

    /// JavaScript property name under `tools`.
    pub fn js_name(self) -> &'static str {
        match self {
            Self::ReadFile => "readFile",
            Self::ReadFiles => "readFiles",
            Self::SearchText => "searchText",
            Self::GetOutline => "getOutline",
            Self::FindSymbols => "findSymbols",
            Self::ListFiles => "listFiles",
            Self::ReadSkill => "readSkill",
            Self::ReadSpill => "readSpill",
            Self::GitStatus => "gitStatus",
            Self::GitDiff => "gitDiff",
            Self::GitLog => "gitLog",
            Self::GitShow => "gitShow",
            Self::GitRestore => "gitRestore",
            Self::ApplyPatch => "applyPatch",
            Self::EditFile => "editFile",
            Self::WriteFile => "writeFile",
            Self::DeleteFile => "deleteFile",
            Self::MoveFile => "moveFile",
            Self::RunPreset => "runPreset",
            Self::PublishPr => "publishPr",
            Self::Diagnostics => "diagnostics",
        }
    }

    /// Qualified tool symbol (`tools.<name>`).
    pub fn qualified_name(self) -> &'static str {
        match self {
            Self::ReadFile => "tools.readFile",
            Self::ReadFiles => "tools.readFiles",
            Self::SearchText => "tools.searchText",
            Self::GetOutline => "tools.getOutline",
            Self::FindSymbols => "tools.findSymbols",
            Self::ListFiles => "tools.listFiles",
            Self::ReadSkill => "tools.readSkill",
            Self::ReadSpill => "tools.readSpill",
            Self::GitStatus => "tools.gitStatus",
            Self::GitDiff => "tools.gitDiff",
            Self::GitLog => "tools.gitLog",
            Self::GitShow => "tools.gitShow",
            Self::GitRestore => "tools.gitRestore",
            Self::ApplyPatch => "tools.applyPatch",
            Self::EditFile => "tools.editFile",
            Self::WriteFile => "tools.writeFile",
            Self::DeleteFile => "tools.deleteFile",
            Self::MoveFile => "tools.moveFile",
            Self::RunPreset => "tools.runPreset",
            Self::PublishPr => "tools.publishPr",
            Self::Diagnostics => "tools.diagnostics",
        }
    }

    /// Looks up a built-in tool by its JavaScript method name.
    pub fn from_js_name(name: &str) -> Option<Self> {
        match name {
            "readFile" => Some(Self::ReadFile),
            "readFiles" => Some(Self::ReadFiles),
            "searchText" => Some(Self::SearchText),
            "getOutline" => Some(Self::GetOutline),
            "findSymbols" => Some(Self::FindSymbols),
            "listFiles" => Some(Self::ListFiles),
            "readSkill" => Some(Self::ReadSkill),
            "readSpill" => Some(Self::ReadSpill),
            "gitStatus" => Some(Self::GitStatus),
            "gitDiff" => Some(Self::GitDiff),
            "gitLog" => Some(Self::GitLog),
            "gitShow" => Some(Self::GitShow),
            "gitRestore" => Some(Self::GitRestore),
            "applyPatch" => Some(Self::ApplyPatch),
            "editFile" => Some(Self::EditFile),
            "writeFile" => Some(Self::WriteFile),
            "deleteFile" => Some(Self::DeleteFile),
            "moveFile" => Some(Self::MoveFile),
            "runPreset" => Some(Self::RunPreset),
            "publishPr" => Some(Self::PublishPr),
            "diagnostics" => Some(Self::Diagnostics),
            _ => None,
        }
    }

    /// Concise TypeScript signature returned by `search_tools` and frozen into Block 1b of the
    /// prompt prefix, naming the key fields of the result instead of `Promise<any>`.
    ///
    /// Every arm is profile-independent: Block 1b is shared by every bee working on the
    /// repository, so it cannot encode one profile's allowlist. `tools.runPreset` therefore
    /// declares `preset: string`; `ToolRegistry::build` swaps in the policy-scoped union for
    /// `search_tools`, and the host rejects any preset outside the active allowlist.
    pub fn ts_signature(self) -> &'static str {
        match self {
            Self::ReadFile => {
                "tools.readFile(args: { path: string, startLine?: number, endLine?: number }): Promise<{ path, startLine, endLine, totalLines, content } | { notFound, suggestions }>"
            }
            Self::ReadFiles => {
                "tools.readFiles(args: { requests: { path: string, startLine?: number, endLine?: number }[] }): Promise<{ reads: ({ path, startLine, endLine, totalLines, content } | { notFound, suggestions })[], total }>"
            }
            Self::SearchText => {
                // A missing path answers with the empty result fields *and* `notFound` +
                // `suggestions` (`files: []` when `filesOnly`), so one arm names both together and
                // a model can map over `hits` without tripping over a missing key. A search that ran
                // and matched nothing stays `{ hits: [], total: 0 }` with no `notFound`, and
                // successful results keep their populated arrays, so the three stay distinct.
                "tools.searchText(args: { query: string, path?: string, glob?: string, maxResults?: number, contextLines?: number, filesOnly?: boolean, caseSensitive?: boolean, multiline?: boolean }): Promise<{ hits: { path, line, text, contextBefore?, contextAfter? }[], total, truncated? } | { hits: [], total: 0 } | { files: string[], total, truncated? } | { hits: [], total: 0, truncated: false, notFound, suggestions, files?: [] }>"
            }
            Self::GetOutline => {
                "tools.getOutline(args: { path: string }): Promise<{ path, language, symbols: { name, kind, line, endLine, container? }[], total, truncated? }>"
            }
            Self::FindSymbols => {
                "tools.findSymbols(args: { query: string, path?: string, glob?: string, kind?: string }): Promise<{ symbols: { path, name, kind, line, endLine, container? }[], total, scannedFiles, truncated? } | { notFound, suggestions }>"
            }
            Self::ListFiles => {
                "tools.listFiles(args?: { path?: string, glob?: string, maxResults?: number, includeIgnored?: boolean }): Promise<{ files: string[], total } | { notFound, suggestions }>"
            }
            Self::ReadSkill => {
                "tools.readSkill(args: { name: string }): Promise<{ name, path, content }>"
            }
            Self::ReadSpill => {
                "tools.readSpill(args: { id: string, startLine?: number, endLine?: number, tailLines?: number, query?: string, contextLines?: number, maxResults?: number, caseSensitive?: boolean, regex?: boolean }): Promise<{ id, startLine, endLine, totalLines, content } | { id, query, totalLines, hits: { line, text, contextBefore?, contextAfter? }[], total, truncated }>"
            }
            Self::GitStatus => {
                "tools.gitStatus(): Promise<{ branch, upstream, ahead, behind, entries: { status, path, origPath? }[], total, filteredSensitive }>"
            }
            Self::GitDiff => {
                "tools.gitDiff(args?: { path?: string, staged?: boolean, base?: string }): Promise<{ path, staged, base, files: string[], total, filteredSensitive, diff, truncated }>"
            }
            Self::GitLog => {
                "tools.gitLog(args?: { limit?: number, path?: string }): Promise<{ commits: { hash, shortHash, author, date, subject }[], total, limit, path, truncated }>"
            }
            Self::GitShow => {
                "tools.gitShow(args: { rev: string, path?: string, startLine?: number, endLine?: number }): Promise<{ mode: \"commit\", hash, shortHash, author, date, subject, body, files: string[], total, filteredSensitive, diff, truncated } | { mode: \"file\", rev, commitSha, path, startLine, endLine, totalLines, content, truncated }>"
            }
            Self::GitRestore => {
                "tools.gitRestore(args: { path: string, source?: string }): Promise<{ path, source, commitSha, restored, bytes, created, changes: { startLine, endLine, before?, after? }[] }>"
            }
            Self::ApplyPatch => {
                "tools.applyPatch(args: { path?: string, patch: string }): Promise<{ files: { path, bytes, created }[], total, changes: { path, startLine, endLine, before?, after? }[], path?, bytes?, created? }>"
            }
            Self::EditFile => {
                "tools.editFile(args: { path: string, oldText?: string, newText?: string, replaceAll?: boolean, expectedLine?: number, edits?: { oldText: string, newText: string, replaceAll?: boolean, expectedLine?: number }[] }): Promise<{ path, bytes, replacements, edits, created, changes: { startLine, endLine, before?, after? }[] }>"
            }
            Self::WriteFile => {
                "tools.writeFile(args: { path: string, content: string }): Promise<{ path, bytes, created, changes: { startLine, endLine, before?, after? }[] }>"
            }
            Self::DeleteFile => {
                "tools.deleteFile(args: { path: string }): Promise<{ path, deleted }>"
            }
            Self::MoveFile => {
                "tools.moveFile(args: { from: string, to: string }): Promise<{ from, to, moved }>"
            }
            Self::RunPreset => {
                "tools.runPreset(args: { preset: string, args?: string[] }): Promise<{ preset, exitCode, stdout, stderr, timedOut, stdoutTruncated, stderrTruncated, spilled?, hint? }>"
            }
            Self::PublishPr => {
                "tools.publishPr(args: { commitMessage: string, title: string, body?: string, branchName?: string, baseBranch?: string, draft?: boolean }): Promise<{ commitSha, branchName, baseBranch, prUrl, created, draft: boolean, markedReadyForReview: boolean }>"
            }
            Self::Diagnostics => {
                "tools.diagnostics(args?: { runner?: string, path?: string, includeWarnings?: boolean, maxDiagnostics?: number }): Promise<{ runner, preset, exitCode, timedOut, errorCount, warningCount, diagnostics: { path, line, column?, severity, code?, message }[], filteredSensitive, truncated, rawSpillId? }>"
            }
        }
    }

    /// Short description used for keyword matching in `search_tools`.
    pub fn summary(self) -> &'static str {
        match self {
            Self::ReadFile => "Read UTF-8 file contents within the workspace",
            Self::ReadFiles => {
                "Read several files or line ranges in one call, served from the whole-file read cache"
            }
            Self::SearchText => {
                "Search text patterns across workspace files, with context lines and file-only modes"
            }
            Self::GetOutline => {
                "Outline a source file's symbols (functions, types, methods) with line ranges; supports Rust, TypeScript, JavaScript, Python, Go, Swift, Java, Kotlin, C/C++, and C#"
            }
            Self::FindSymbols => {
                "Find symbol definitions by name across workspace files (Rust, TypeScript, JavaScript, Python, Go, Swift, Java, Kotlin, C/C++, and C#), served from the read cache"
            }
            Self::ListFiles => "List workspace files optionally filtered by path or glob",
            Self::ReadSkill => "Read an explicit named skill document on demand",
            Self::ReadSpill => {
                "Read line ranges, the last lines, or matching lines (with context) from a spilled tool output in this session"
            }
            Self::GitStatus => {
                "Show git working tree status (read-only, runs directly in the broker)"
            }
            Self::GitDiff => {
                "Show git diff of the working tree or index (read-only, optional path, staged or base revision)"
            }
            Self::GitLog => "Show recent git commits (read-only, optional limit or path)",
            Self::GitShow => {
                "Show one historical commit's metadata and diff, or one file's contents at a revision (read-only)"
            }
            Self::GitRestore => {
                "Restore one scoped file from a commit (default HEAD) by writing its historical blob back, without running git checkout"
            }
            Self::ApplyPatch => {
                "Apply a unified diff (single-file or multi-file) to update or create files within allowed scope paths"
            }
            Self::EditFile => {
                "Replace exact text in a file, or apply several atomic edits in one call (or create a new file) within allowed scope paths"
            }
            Self::WriteFile => {
                "Create or overwrite a UTF-8 file atomically within allowed scope paths"
            }
            Self::DeleteFile => "Delete a file within allowed scope paths",
            Self::MoveFile => {
                "Move or rename a regular file within allowed scope paths (never over an existing file)"
            }
            Self::RunPreset => "Run an allowlisted project command preset in the OS sandbox",
            Self::PublishPr => {
                "Stage scoped worktree changes, commit, push branch, and open a GitHub pull request"
            }
            Self::Diagnostics => {
                "Run a stateless structured diagnostics check (cargo/tsc/ruff/mypy/go/eslint/biome/gradle/mvn/swift) and return machine-readable diagnostics"
            }
        }
    }

    /// Returns whether this built-in tool is exposed under the unified `read_only` switch.
    ///
    /// Fail-closed: file mutation and PR publishing are read-write only, so a read-only worker
    /// never sees `editFile`, `applyPatch`, `writeFile`, `deleteFile`, `moveFile`,
    /// `gitRestore` or `publishPr`. Everything else - the read primitives, the read-only git
    /// inspection tools, `runPreset` (bounded by `[presets].allow`) and `diagnostics` - is
    /// available to both modes. Publishing additionally requires the session's
    /// `allowPublishPr` resolution; see [`BuiltinTool::is_allowed_with_policy`].
    pub fn is_allowed_in_mode(self, read_only: bool) -> bool {
        match self {
            Self::ReadFile
            | Self::ReadFiles
            | Self::SearchText
            | Self::GetOutline
            | Self::FindSymbols
            | Self::ListFiles
            | Self::ReadSkill
            | Self::ReadSpill
            | Self::GitStatus
            | Self::GitDiff
            | Self::GitLog
            | Self::GitShow
            | Self::RunPreset
            | Self::Diagnostics => true,
            Self::ApplyPatch
            | Self::EditFile
            | Self::WriteFile
            | Self::DeleteFile
            | Self::MoveFile
            | Self::GitRestore
            | Self::PublishPr => !read_only,
        }
    }

    /// Compatibility wrapper keyed by [`PolicyProfile`].
    pub fn is_allowed_in_profile(self, profile: PolicyProfile) -> bool {
        self.is_allowed_in_mode(profile.is_read_only())
    }

    /// Returns whether this built-in tool is exposed under `policy`.
    ///
    /// `publishPr` is the one tool narrowed by more than the profile: a session whose
    /// resolved `allowPublishPr` is `false` must not discover it, see it in the frozen
    /// prompt prefix, or call it (pre-flight rejects the symbol), even as `editor`.
    pub fn is_allowed_with_policy(self, policy: &PolicyEngine) -> bool {
        self.is_allowed_in_mode(policy.is_read_only())
            && match self {
                Self::PublishPr => policy.allows_publish_pr(),
                _ => true,
            }
    }
}

/// Metadata for a registered tool in [`ToolRegistry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolEntry {
    pub namespace: ToolNamespace,
    /// Qualified JS symbol (e.g. `tools.readFile` or `mcp.docs.lookup`).
    pub qualified_name: String,
    /// Concise TypeScript-style function signature.
    pub ts_signature: String,
    /// Concise summary for search ranking.
    pub summary: String,
    /// Whether the active `PolicyEngine` permits calling this tool.
    pub allowed: bool,
    /// For MCP tools: JS server identifier.
    pub mcp_server: Option<String>,
    /// For MCP tools: JS tool identifier.
    pub mcp_tool: Option<String>,
    /// For MCP tools: original upstream MCP tool name.
    pub mcp_raw_tool: Option<String>,
    /// For MCP tools: resolved classification.
    pub mcp_kind: Option<McpToolKind>,
}

/// Request payload for `search_tools`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchToolsRequest {
    pub query: String,
    #[serde(default)]
    pub namespace: Option<ToolNamespace>,
}

/// Single hit returned by `search_tools`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSearchHit {
    pub name: String,
    pub namespace: ToolNamespace,
    pub signature: String,
    pub summary: String,
}

/// Response payload for `search_tools` (capped at [`MAX_SEARCH_RESULTS`] = 16 hits).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchToolsResponse {
    pub tools: Vec<ToolSearchHit>,
    pub total_matches: usize,
    pub truncated: bool,
}

/// Lookup result for pre-flight symbol validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolStatus {
    /// Tool is registered and permitted under the active policy.
    Allowed,
    /// Tool is registered, but denied under the active policy.
    DeniedByProfile,
    /// Tool does not exist in the registry.
    Unknown,
}

/// `tools.runPreset` signature whose `preset` type is the union of the presets `policy` allows,
/// so `search_tools` tells the model exactly which names exist (`never` when none do).
///
/// Only the `search_tools` index carries this profile-scoped union; Block 1b of the frozen
/// prefix uses the profile-independent [`BuiltinTool::ts_signature`] instead.
fn run_preset_signature(policy: &PolicyEngine) -> String {
    let literals: Vec<String> = policy
        .preset_allowlist()
        .allowed_presets()
        .iter()
        .map(|name| serde_json::Value::String(name.clone()).to_string())
        .collect();
    let preset_type = if literals.is_empty() {
        "never".to_string()
    } else {
        literals.join(" | ")
    };
    format!(
        "tools.runPreset(args: {{ preset: {preset_type}, args?: string[] }}): Promise<{{ preset, exitCode, stdout, stderr, timedOut, stdoutTruncated, stderrTruncated, spilled?, hint? }}>"
    )
}

/// Deterministic, profile-aware index of all built-in and downstream MCP tools.
#[derive(Debug, Clone)]
pub struct ToolRegistry {
    profile: PolicyProfile,
    entries: BTreeMap<String, ToolEntry>,
}

impl ToolRegistry {
    /// Builds a registry containing all built-in tools filtered by `policy`, plus any
    /// pre-discovered MCP tool descriptors.
    pub fn build(policy: &PolicyEngine, mcp_entries: Vec<ToolEntry>) -> Self {
        let profile = policy.profile();
        let mut entries = BTreeMap::new();

        for builtin in BuiltinTool::ALL {
            let allowed = builtin.is_allowed_with_policy(policy);
            let qualified_name = builtin.qualified_name().to_string();
            let ts_signature = match builtin {
                BuiltinTool::RunPreset => run_preset_signature(policy),
                other => other.ts_signature().to_string(),
            };
            entries.insert(
                qualified_name.clone(),
                ToolEntry {
                    namespace: ToolNamespace::Tools,
                    qualified_name,
                    ts_signature,
                    summary: builtin.summary().to_string(),
                    allowed,
                    mcp_server: None,
                    mcp_tool: None,
                    mcp_raw_tool: None,
                    mcp_kind: None,
                },
            );
        }

        for entry in mcp_entries {
            entries.insert(entry.qualified_name.clone(), entry);
        }

        Self { profile, entries }
    }

    /// Returns the active [`PolicyProfile`].
    pub fn profile(&self) -> PolicyProfile {
        self.profile
    }

    /// Returns `true` when the index was built for a read-only worker.
    pub fn is_read_only(&self) -> bool {
        self.profile.is_read_only()
    }

    /// Checks whether a qualified symbol (`tools.<name>` or `mcp.<server>.<tool>`) is registered
    /// and permitted under the active policy.
    pub fn check_symbol(&self, qualified_name: &str) -> SymbolStatus {
        match self.entries.get(qualified_name) {
            Some(entry) if entry.allowed => SymbolStatus::Allowed,
            Some(_) => SymbolStatus::DeniedByProfile,
            None => SymbolStatus::Unknown,
        }
    }

    /// Returns all permitted built-in tools in deterministic order.
    pub fn allowed_builtins(&self) -> Vec<BuiltinTool> {
        BuiltinTool::ALL
            .into_iter()
            .filter(|t| {
                self.entries
                    .get(t.qualified_name())
                    .is_some_and(|e| e.allowed)
            })
            .collect()
    }

    /// Returns all permitted MCP tool entries in deterministic order.
    pub fn allowed_mcp_tools(&self) -> Vec<&ToolEntry> {
        self.entries
            .values()
            .filter(|e| e.namespace == ToolNamespace::Mcp && e.allowed)
            .collect()
    }

    /// Renders Block 1b of the frozen prompt prefix: the signature of every one of the 21
    /// built-in tools, one per line, in [`BuiltinTool::ALL`] order.
    ///
    /// The block is deliberately independent of the active policy. Block 1b is shared by every
    /// bee working on a repository, so a per-profile or per-preset rendering would split the
    /// provider prompt cache into one entry per role and configuration — and the presets are
    /// already named in the dynamic tail the model reads on every turn. The model therefore
    /// starts every session knowing the built-ins (`search_tools` is then only needed for MCP
    /// tools), while the permissions stay where they are enforced: [`ToolRegistry::check_symbol`],
    /// pre-flight validation, and the host `PolicyEngine` each reject a tool or preset the active
    /// policy does not allow.
    pub fn frozen_builtin_signatures() -> String {
        BuiltinTool::ALL
            .into_iter()
            .map(|tool| format!("- {}", tool.ts_signature()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Executes `search_tools`, returning at most `MAX_SEARCH_RESULTS` permitted tools.
    pub fn search(&self, req: &SearchToolsRequest) -> SearchToolsResponse {
        self.search_with_limit(req, MAX_SEARCH_RESULTS)
    }

    /// Executes `search_tools`, returning at most `max_results` permitted tools.
    pub fn search_with_limit(
        &self,
        req: &SearchToolsRequest,
        max_results: usize,
    ) -> SearchToolsResponse {
        let cap = max_results.max(1);
        let terms = query_terms(&req.query);

        // Every term matching is a strong hit; when nothing matches all terms, partial matches are
        // still returned (ranked by how many terms they matched) instead of an empty answer. Most
        // empty searches in practice are loose natural-language queries, not unknown tools.
        let mut full: Vec<(u32, &ToolEntry)> = Vec::new();
        let mut partial: Vec<(usize, u32, &ToolEntry)> = Vec::new();
        for entry in self
            .entries
            .values()
            .filter(|entry| entry.allowed)
            .filter(|entry| req.namespace.is_none_or(|ns| entry.namespace == ns))
        {
            if terms.is_empty() {
                full.push((1, entry));
                continue;
            }
            let name_lower = entry.qualified_name.to_ascii_lowercase();
            let sig_lower = entry.ts_signature.to_ascii_lowercase();
            let summary_lower = entry.summary.to_ascii_lowercase();

            let mut score: u32 = 0;
            let mut matched = 0usize;
            for term in &terms {
                if name_lower == *term {
                    score += 100;
                } else if name_lower.contains(term) {
                    score += 40;
                } else if term_matches(&sig_lower, term) {
                    score += 20;
                } else if term_matches(&summary_lower, term) {
                    score += 10;
                } else {
                    continue;
                }
                matched += 1;
            }
            if matched == 0 {
                continue;
            }
            if matched == terms.len() {
                full.push((score, entry));
            } else {
                partial.push((matched, score, entry));
            }
        }

        let scored: Vec<(u32, &ToolEntry)> = if full.is_empty() {
            partial.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.2.qualified_name.cmp(&b.2.qualified_name))
            });
            partial
                .into_iter()
                .map(|(_, score, entry)| (score, entry))
                .collect()
        } else {
            full
        };

        // Deterministic sort: highest score first, then lexicographical by qualified_name.
        let mut scored = scored;
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.qualified_name.cmp(&b.1.qualified_name))
        });

        let total_matches = scored.len();
        let truncated = total_matches > cap;
        let tools = scored
            .into_iter()
            .take(cap)
            .map(|(_, entry)| ToolSearchHit {
                name: entry.qualified_name.clone(),
                namespace: entry.namespace,
                signature: entry.ts_signature.clone(),
                summary: entry.summary.clone(),
            })
            .collect();

        SearchToolsResponse {
            tools,
            total_matches,
            truncated,
        }
    }
}

/// Splits a free-form query into lowercase alphanumeric terms.
///
/// Punctuation, dots, underscores and slashes separate terms, so `read_file`, `tools.readFile`
/// and `read file` all search for the same words.
fn query_terms(query: &str) -> Vec<String> {
    query
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether `haystack` contains `term` or a crude stem of it.
///
/// A model asking for "editing" or "reads" should still find `editFile` / `readFile`, so common
/// English suffixes are trimmed before the last containment attempt.
fn term_matches(haystack: &str, term: &str) -> bool {
    if haystack.contains(term) {
        return true;
    }
    for suffix in ["ing", "ed", "es", "s"] {
        if let Some(stem) = term.strip_suffix(suffix)
            && stem.len() >= 3
            && haystack.contains(stem)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbee_core::{PolicyConfig, PresetsConfig};

    fn policy(profile: PolicyProfile) -> PolicyEngine {
        let dir = std::env::temp_dir();
        PolicyEngine::new(PolicyConfig {
            profile,
            worktree_root: dir.clone(),
            scope_paths: vec!["**".to_string()],
            session_temp_dir: Some(dir),
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: std::collections::BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: true,
        })
        .expect("policy")
    }

    fn search(registry: &ToolRegistry, query: &str) -> SearchToolsResponse {
        registry.search(&SearchToolsRequest {
            query: query.to_string(),
            namespace: None,
        })
    }

    #[test]
    fn read_files_is_exposed_to_every_profile_while_writers_stay_editor_only() {
        for profile in PolicyProfile::ALL {
            let registry = ToolRegistry::build(&policy(profile), Vec::new());
            assert_eq!(
                registry.check_symbol("tools.readFiles"),
                SymbolStatus::Allowed,
                "readFiles must be a read primitive in {profile:?}"
            );
        }

        let scout = ToolRegistry::build(&policy(PolicyProfile::Scout), Vec::new());
        assert_eq!(scout.check_symbol("tools.readFile"), SymbolStatus::Allowed);
        assert_eq!(
            scout.check_symbol("tools.editFile"),
            SymbolStatus::DeniedByProfile
        );
        assert_eq!(
            scout.check_symbol("tools.applyPatch"),
            SymbolStatus::DeniedByProfile
        );

        let editor = ToolRegistry::build(&policy(PolicyProfile::Editor), Vec::new());
        assert_eq!(editor.check_symbol("tools.editFile"), SymbolStatus::Allowed);
        assert_eq!(
            editor.check_symbol("tools.applyPatch"),
            SymbolStatus::Allowed
        );
    }

    #[test]
    fn publish_pr_stays_denied_and_unsearchable_when_not_allowed() {
        use workbee_core::{PolicyConfig, PresetsConfig};

        let denied = PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: std::env::temp_dir(),
            scope_paths: vec!["**".to_string()],
            session_temp_dir: None,
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: std::collections::BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        })
        .expect("policy");
        assert!(!denied.allows_publish_pr());

        let registry = ToolRegistry::build(&denied, Vec::new());
        assert_eq!(
            registry.check_symbol("tools.publishPr"),
            SymbolStatus::DeniedByProfile
        );
        assert!(
            search(&registry, "publishPr").tools.is_empty(),
            "search_tools must not surface publishPr when allowPublishPr is false"
        );
        // Block 1b is shared by every bee on the repository, so it lists the tool while the
        // policy keeps refusing to run it; the dynamic tail tells the model what it may use.
        let block = ToolRegistry::frozen_builtin_signatures();
        assert!(
            block.contains("- tools.publishPr("),
            "Block 1b must stay profile-independent: {block}"
        );
        // Other editor tools stay exposed.
        assert_eq!(
            registry.check_symbol("tools.editFile"),
            SymbolStatus::Allowed
        );
    }

    #[test]
    fn git_restore_is_editor_only_with_its_scoped_signature() {
        use crate::action_observer::is_read_only_builtin;

        assert!(!BuiltinTool::GitRestore.is_allowed_in_profile(PolicyProfile::Scout));
        assert!(!BuiltinTool::GitRestore.is_allowed_in_profile(PolicyProfile::Verifier));
        assert!(BuiltinTool::GitRestore.is_allowed_in_profile(PolicyProfile::Editor));
        assert!(!is_read_only_builtin("gitRestore"));

        for profile in [PolicyProfile::Scout, PolicyProfile::Verifier] {
            let registry = ToolRegistry::build(&policy(profile), Vec::new());
            assert_eq!(
                registry.check_symbol("tools.gitRestore"),
                SymbolStatus::DeniedByProfile,
                "gitRestore must stay hidden under {profile:?}"
            );
            assert!(
                search(&registry, "gitRestore").tools.is_empty(),
                "search_tools must not surface gitRestore under {profile:?}"
            );
        }
        // Block 1b lists every built-in for every profile; the policy checked above is what keeps
        // the tool out of reach, and that boundary is unchanged.
        assert!(
            ToolRegistry::frozen_builtin_signatures().contains("- tools.gitRestore("),
            "Block 1b must stay profile-independent"
        );

        let editor = ToolRegistry::build(&policy(PolicyProfile::Editor), Vec::new());
        assert_eq!(
            editor.check_symbol("tools.gitRestore"),
            SymbolStatus::Allowed
        );
        let hit = search(&editor, "gitRestore")
            .tools
            .into_iter()
            .find(|hit| hit.name == "tools.gitRestore")
            .expect("gitRestore is listed");
        assert_eq!(
            hit.signature,
            "tools.gitRestore(args: { path: string, source?: string }): Promise<{ path, source, commitSha, restored, bytes, created, changes: { startLine, endLine, before?, after? }[] }>"
        );
        assert_eq!(
            BuiltinTool::from_js_name("gitRestore"),
            Some(BuiltinTool::GitRestore)
        );
        assert_eq!(BuiltinTool::GitRestore.js_name(), "gitRestore");
        assert_eq!(BuiltinTool::GitRestore.qualified_name(), "tools.gitRestore");
    }

    #[test]
    fn search_tools_hides_editor_only_tools_from_scout() {
        let scout = ToolRegistry::build(&policy(PolicyProfile::Scout), Vec::new());
        let hits = search(&scout, "readFiles");
        assert!(
            hits.tools.iter().any(|hit| hit.name == "tools.readFiles"),
            "{hits:?}"
        );
        let edits = search(&scout, "edits");
        assert!(
            edits
                .tools
                .iter()
                .all(|hit| hit.name != "tools.editFile" && hit.name != "tools.applyPatch"),
            "scout must not discover editor-only tools: {edits:?}"
        );
    }

    #[test]
    fn search_tools_returns_the_new_signatures() {
        let editor = ToolRegistry::build(&policy(PolicyProfile::Editor), Vec::new());

        let read = search(&editor, "readFiles");
        let hit = read
            .tools
            .iter()
            .find(|hit| hit.name == "tools.readFiles")
            .expect("readFiles is listed");
        assert!(hit.signature.contains("requests:"), "{}", hit.signature);

        let edit = search(&editor, "editFile");
        let hit = edit
            .tools
            .iter()
            .find(|hit| hit.name == "tools.editFile")
            .expect("editFile is listed");
        assert!(hit.signature.contains("edits?:"), "{}", hit.signature);
        assert!(
            hit.signature.contains("expectedLine?:"),
            "{}",
            hit.signature
        );

        let patch = search(&editor, "applyPatch");
        let hit = patch
            .tools
            .iter()
            .find(|hit| hit.name == "tools.applyPatch")
            .expect("applyPatch is listed");
        assert!(hit.signature.contains("path?:"), "{}", hit.signature);
    }

    #[test]
    fn publish_pr_signature_names_the_pr_state_fields_it_returns() {
        // The host returns { commitSha, branchName, baseBranch, prUrl, created, draft,
        // markedReadyForReview }: a draft PR can be promoted to ready by a later call, so the two
        // state fields must be visible in the signature the model reads.
        let signature = BuiltinTool::PublishPr.ts_signature();
        for field in [
            "commitSha",
            "branchName",
            "baseBranch",
            "prUrl",
            "created",
            "draft: boolean",
            "markedReadyForReview: boolean",
        ] {
            assert!(
                signature.contains(field),
                "{field} missing from {signature}"
            );
        }

        // Block 1b and search_tools render the same signature, so both tell the model the state.
        assert!(
            ToolRegistry::frozen_builtin_signatures().contains(signature),
            "Block 1b must carry the publishPr return fields: {signature}"
        );

        let editor = ToolRegistry::build(&policy(PolicyProfile::Editor), Vec::new());
        let found = search(&editor, "publishPr");
        let hit = found
            .tools
            .iter()
            .find(|hit| hit.name == "tools.publishPr")
            .expect("publishPr is listed when allowPublishPr is true");
        assert_eq!(hit.signature, signature);
    }

    #[test]
    fn readonly_git_tools_are_exposed_to_scout_and_editor_with_their_signatures() {
        for profile in [PolicyProfile::Scout, PolicyProfile::Editor] {
            let registry = ToolRegistry::build(&policy(profile), Vec::new());
            for name in ["tools.gitStatus", "tools.gitDiff", "tools.gitLog"] {
                assert_eq!(
                    registry.check_symbol(name),
                    SymbolStatus::Allowed,
                    "{name} must be a read primitive in {profile:?}"
                );
            }
        }

        let scout = ToolRegistry::build(&policy(PolicyProfile::Scout), Vec::new());
        let hits = search(&scout, "gitDiff");
        let hit = hits
            .tools
            .iter()
            .find(|hit| hit.name == "tools.gitDiff")
            .expect("gitDiff is listed");
        assert_eq!(
            hit.signature,
            "tools.gitDiff(args?: { path?: string, staged?: boolean, base?: string }): Promise<{ path, staged, base, files: string[], total, filteredSensitive, diff, truncated }>"
        );

        let log = search(&scout, "gitLog");
        let hit = log
            .tools
            .iter()
            .find(|hit| hit.name == "tools.gitLog")
            .expect("gitLog is listed");
        assert_eq!(
            hit.signature,
            "tools.gitLog(args?: { limit?: number, path?: string }): Promise<{ commits: { hash, shortHash, author, date, subject }[], total, limit, path, truncated }>"
        );

        let status = search(&scout, "gitStatus");
        let hit = status
            .tools
            .iter()
            .find(|hit| hit.name == "tools.gitStatus")
            .expect("gitStatus is listed");
        assert_eq!(
            hit.signature,
            "tools.gitStatus(): Promise<{ branch, upstream, ahead, behind, entries: { status, path, origPath? }[], total, filteredSensitive }>"
        );
    }

    #[test]
    fn git_show_is_read_only_in_every_profile_with_its_dual_mode_signature() {
        use crate::action_observer::is_read_only_builtin;

        for profile in PolicyProfile::ALL {
            let registry = ToolRegistry::build(&policy(profile), Vec::new());
            assert_eq!(
                registry.check_symbol("tools.gitShow"),
                SymbolStatus::Allowed,
                "gitShow must be a read primitive in {profile:?}"
            );
        }
        assert!(is_read_only_builtin("gitShow"));

        let scout = ToolRegistry::build(&policy(PolicyProfile::Scout), Vec::new());
        let show = search(&scout, "gitShow");
        let hit = show
            .tools
            .iter()
            .find(|hit| hit.name == "tools.gitShow")
            .expect("gitShow is listed");
        assert_eq!(
            hit.signature,
            "tools.gitShow(args: { rev: string, path?: string, startLine?: number, endLine?: number }): Promise<{ mode: \"commit\", hash, shortHash, author, date, subject, body, files: string[], total, filteredSensitive, diff, truncated } | { mode: \"file\", rev, commitSha, path, startLine, endLine, totalLines, content, truncated }>"
        );
    }

    #[test]
    fn symbol_navigation_tools_are_read_only_and_listed_with_full_signatures() {
        for profile in PolicyProfile::ALL {
            let registry = ToolRegistry::build(&policy(profile), Vec::new());
            assert_eq!(
                registry.check_symbol("tools.getOutline"),
                SymbolStatus::Allowed,
                "getOutline must be a read primitive in {profile:?}"
            );
            assert_eq!(
                registry.check_symbol("tools.findSymbols"),
                SymbolStatus::Allowed,
                "findSymbols must be a read primitive in {profile:?}"
            );
        }

        let editor = ToolRegistry::build(&policy(PolicyProfile::Editor), Vec::new());

        let outline = search(&editor, "getOutline");
        let hit = outline
            .tools
            .iter()
            .find(|hit| hit.name == "tools.getOutline")
            .expect("getOutline is listed");
        assert_eq!(
            hit.signature,
            "tools.getOutline(args: { path: string }): Promise<{ path, language, symbols: { name, kind, line, endLine, container? }[], total, truncated? }>"
        );

        let symbols = search(&editor, "findSymbols");
        let hit = symbols
            .tools
            .iter()
            .find(|hit| hit.name == "tools.findSymbols")
            .expect("findSymbols is listed");
        assert!(hit.signature.contains("kind?:"), "{}", hit.signature);
        assert!(hit.signature.contains("glob?:"), "{}", hit.signature);

        let text = search(&editor, "searchText");
        let hit = text
            .tools
            .iter()
            .find(|hit| hit.name == "tools.searchText")
            .expect("searchText is listed");
        for expected in [
            "contextLines?:",
            "filesOnly?:",
            "caseSensitive?:",
            "multiline?:",
        ] {
            assert!(hit.signature.contains(expected), "{}", hit.signature);
        }
    }

    /// A search that ran and matched nothing answers `{ hits: [], total: 0 }`, while a missing
    /// path answers with those same empty fields *plus* `notFound`, `suggestions` and
    /// `truncated: false` (`files: []` when `filesOnly`). A model that cannot tell the shapes
    /// apart retries the same bad path or reads `hits` off an answer that lacks it, so the
    /// signature has to declare both as separate arms.
    #[test]
    fn search_text_signature_distinguishes_empty_hits_from_a_missing_path() {
        let editor = ToolRegistry::build(&policy(PolicyProfile::Editor), Vec::new());
        let hit = search(&editor, "searchText")
            .tools
            .into_iter()
            .find(|hit| hit.name == "tools.searchText")
            .expect("searchText is listed");
        let signature = hit.signature;

        let result = signature
            .split_once("Promise<")
            .expect("signature declares its result")
            .1
            .strip_suffix('>')
            .expect("signature closes its result union");
        let arms: Vec<&str> = result.split(" | ").collect();

        // "Searched, nothing matched": empty hits and no notFound/suggestions.
        let empty = arms
            .iter()
            .find(|arm| **arm == "{ hits: [], total: 0 }")
            .unwrap_or_else(|| panic!("empty-hits arm must stay declared: {arms:?}"));
        assert!(!empty.contains("notFound"), "{empty}");

        // "That path does not exist": the empty fields coexist with notFound and suggestions.
        let missing = arms
            .iter()
            .find(|arm| arm.contains("notFound"))
            .unwrap_or_else(|| panic!("missing-path arm must be declared: {arms:?}"));
        assert!(missing.contains("hits: []"), "{missing}");
        assert!(missing.contains("total: 0"), "{missing}");
        assert!(missing.contains("truncated: false"), "{missing}");
        assert!(missing.contains("suggestions"), "{missing}");
        assert!(missing.contains("files?: []"), "{missing}");

        // Successful results keep their populated shapes.
        assert!(
            arms.iter()
                .any(|arm| arm
                    .contains("hits: { path, line, text, contextBefore?, contextAfter? }[]")),
            "{arms:?}"
        );
        assert!(
            arms.iter().any(|arm| arm.contains("files: string[]")),
            "{arms:?}"
        );
        assert!(signature.contains("truncated?"), "{signature}");
    }

    #[test]
    fn frozen_builtin_signatures_are_profile_independent_and_frozen_into_the_prefix() {
        use workbee_core::{FrozenPrefix, LoadedRules, RulesSource, format_blake3_hash};

        let rules = LoadedRules {
            source: RulesSource::None,
            path: None,
            content: String::new(),
            content_hash: format_blake3_hash(b""),
            estimated_tokens: 0,
            truncated: false,
            warnings: Vec::new(),
        };
        let block = ToolRegistry::frozen_builtin_signatures();

        // The same bytes every time a session starts.
        assert_eq!(block, ToolRegistry::frozen_builtin_signatures());

        // Every built-in is listed exactly once, in registry order, for every profile: Block 1b
        // cannot narrow with the policy or scout, verifier and editor would hash differently.
        let lines: Vec<&str> = block.lines().collect();
        assert_eq!(lines.len(), BuiltinTool::ALL.len(), "{block}");
        for (line, tool) in lines.iter().zip(BuiltinTool::ALL) {
            assert!(
                line.starts_with(&format!("- {}", tool.qualified_name())),
                "{} must render its own signature: {line}",
                tool.qualified_name()
            );
        }

        // Key result fields are named instead of `Promise<any>`.
        assert!(
            block.contains("Promise<{ path, startLine, endLine, totalLines, content }"),
            "{block}"
        );
        assert!(!block.contains("Promise<any>"), "{block}");

        // runPreset is typed against the string type, not against one profile's preset union:
        // which presets a session may actually run is the dynamic tail's job to name and the
        // policy engine's job to enforce.
        let run_preset = lines
            .iter()
            .find(|line| line.starts_with("- tools.runPreset("))
            .unwrap_or_else(|| panic!("runPreset is part of Block 1b: {block}"));
        assert!(run_preset.contains("preset: string"), "{run_preset}");
        assert!(!run_preset.contains("preset: never"), "{run_preset}");
        assert!(!block.contains("\"rg\""), "{block}");
        assert!(!block.contains("\"cargo test\""), "{block}");

        let prefix = |block: &str| FrozenPrefix::assemble("system", &rules, "repo", block);
        let frozen = prefix(&block);
        assert_eq!(frozen.prefix_hash(), prefix(&block).prefix_hash());
        assert_ne!(
            frozen.prefix_hash(),
            prefix("- tools.readFile(): Promise<unknown>").prefix_hash(),
            "Block 1b is hashed into the frozen prefix"
        );
        assert!(frozen.render_system_message().contains("[BUILTIN_TOOLS]"));
    }

    #[test]
    fn search_tools_stems_terms_and_falls_back_to_partial_matches() {
        let editor = ToolRegistry::build(&policy(PolicyProfile::Editor), Vec::new());

        let editing = search(&editor, "editing");
        assert!(
            editing.tools.iter().any(|hit| hit.name == "tools.editFile"),
            "{editing:?}"
        );

        // No tool matches every term, so partial matches are returned instead of nothing.
        let loose = search(&editor, "find symbol usages");
        assert!(loose.total_matches > 0, "{loose:?}");
        assert!(
            loose
                .tools
                .iter()
                .any(|hit| hit.name == "tools.findSymbols"),
            "{loose:?}"
        );

        // An exact query still ranks its tool first.
        let exact = search(&editor, "readFiles");
        assert_eq!(exact.tools[0].name, "tools.readFiles", "{exact:?}");
    }

    #[test]
    fn diagnostics_is_exposed_to_both_modes() {
        assert!(BuiltinTool::Diagnostics.is_allowed_in_mode(true));
        assert!(BuiltinTool::Diagnostics.is_allowed_in_profile(PolicyProfile::Scout));
        assert!(BuiltinTool::Diagnostics.is_allowed_in_profile(PolicyProfile::Verifier));
        assert!(BuiltinTool::Diagnostics.is_allowed_in_profile(PolicyProfile::Editor));
        assert_eq!(BuiltinTool::Diagnostics.js_name(), "diagnostics");
        assert_eq!(
            BuiltinTool::Diagnostics.qualified_name(),
            "tools.diagnostics"
        );
        assert_eq!(
            BuiltinTool::from_js_name("diagnostics"),
            Some(BuiltinTool::Diagnostics)
        );

        let read_only = ToolRegistry::build(&policy(PolicyProfile::Scout), Vec::new());
        assert_eq!(
            read_only.check_symbol("tools.diagnostics"),
            SymbolStatus::Allowed,
            "a read-only worker may run diagnostics presets"
        );
        assert!(
            search(&read_only, "diagnostics")
                .tools
                .iter()
                .any(|hit| hit.name == "tools.diagnostics"),
            "a read-only worker may discover diagnostics"
        );
        // Block 1b is shared by every bee on the repository, so it is mode-independent.
        assert!(
            ToolRegistry::frozen_builtin_signatures().contains("- tools.diagnostics("),
            "Block 1b must stay profile-independent"
        );

        let verifier = ToolRegistry::build(&policy(PolicyProfile::Verifier), Vec::new());
        assert_eq!(
            verifier.check_symbol("tools.diagnostics"),
            SymbolStatus::Allowed,
            "verifier may run diagnostics presets"
        );
        let editor = ToolRegistry::build(&policy(PolicyProfile::Editor), Vec::new());
        assert_eq!(
            editor.check_symbol("tools.diagnostics"),
            SymbolStatus::Allowed
        );
        assert!(
            search(&editor, "diagnostics")
                .tools
                .iter()
                .any(|hit| hit.name == "tools.diagnostics"),
            "editor may run diagnostics presets"
        );
    }
}
