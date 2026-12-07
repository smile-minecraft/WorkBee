//! Profile-filtered tool registry and `search_tools` implementation.
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §5:
//! - Only the fixed 2-tool surface (`search_tools` and `execute_code`) is exposed to the LLM.
//! - `search_tools` filters both `tools.*` and `mcp.<server>.<tool>` by active [`PolicyProfile`]
//!   and returns at most [`MAX_SEARCH_RESULTS`] (8) concise TypeScript signatures.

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
    ApplyPatch,
    EditFile,
    WriteFile,
    DeleteFile,
    MoveFile,
    RunPreset,
    PublishPr,
}

impl BuiltinTool {
    /// All 18 built-in tools in deterministic order.
    pub const ALL: [BuiltinTool; 18] = [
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
        BuiltinTool::ApplyPatch,
        BuiltinTool::EditFile,
        BuiltinTool::WriteFile,
        BuiltinTool::DeleteFile,
        BuiltinTool::MoveFile,
        BuiltinTool::RunPreset,
        BuiltinTool::PublishPr,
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
            Self::ApplyPatch => "applyPatch",
            Self::EditFile => "editFile",
            Self::WriteFile => "writeFile",
            Self::DeleteFile => "deleteFile",
            Self::MoveFile => "moveFile",
            Self::RunPreset => "runPreset",
            Self::PublishPr => "publishPr",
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
            Self::ApplyPatch => "tools.applyPatch",
            Self::EditFile => "tools.editFile",
            Self::WriteFile => "tools.writeFile",
            Self::DeleteFile => "tools.deleteFile",
            Self::MoveFile => "tools.moveFile",
            Self::RunPreset => "tools.runPreset",
            Self::PublishPr => "tools.publishPr",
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
            "applyPatch" => Some(Self::ApplyPatch),
            "editFile" => Some(Self::EditFile),
            "writeFile" => Some(Self::WriteFile),
            "deleteFile" => Some(Self::DeleteFile),
            "moveFile" => Some(Self::MoveFile),
            "runPreset" => Some(Self::RunPreset),
            "publishPr" => Some(Self::PublishPr),
            _ => None,
        }
    }

    /// Concise TypeScript signature returned by `search_tools`.
    pub fn ts_signature(self) -> &'static str {
        match self {
            Self::ReadFile => {
                "tools.readFile(args: { path: string, startLine?: number, endLine?: number }): Promise<any>"
            }
            Self::ReadFiles => {
                "tools.readFiles(args: { requests: { path: string, startLine?: number, endLine?: number }[] }): Promise<any>"
            }
            Self::SearchText => {
                "tools.searchText(args: { query: string, path?: string, glob?: string, maxResults?: number, contextLines?: number, filesOnly?: boolean, caseSensitive?: boolean, multiline?: boolean }): Promise<any>"
            }
            Self::GetOutline => "tools.getOutline(args: { path: string }): Promise<any>",
            Self::FindSymbols => {
                "tools.findSymbols(args: { query: string, path?: string, glob?: string, kind?: string }): Promise<any>"
            }
            Self::ListFiles => {
                "tools.listFiles(args?: { path?: string, glob?: string, maxResults?: number }): Promise<any>"
            }
            Self::ReadSkill => "tools.readSkill(args: { name: string }): Promise<any>",
            Self::ReadSpill => {
                "tools.readSpill(args: { id: string, startLine?: number, endLine?: number }): Promise<any>"
            }
            Self::GitStatus => "tools.gitStatus(): Promise<any>",
            Self::GitDiff => {
                "tools.gitDiff(args?: { path?: string, staged?: boolean, base?: string }): Promise<any>"
            }
            Self::GitLog => "tools.gitLog(args?: { limit?: number, path?: string }): Promise<any>",
            Self::ApplyPatch => {
                "tools.applyPatch(args: { path?: string, patch: string }): Promise<any>"
            }
            Self::EditFile => {
                "tools.editFile(args: { path: string, oldText?: string, newText?: string, replaceAll?: boolean, expectedLine?: number, edits?: { oldText: string, newText: string, replaceAll?: boolean, expectedLine?: number }[] }): Promise<any>"
            }
            Self::WriteFile => {
                "tools.writeFile(args: { path: string, content: string }): Promise<any>"
            }
            Self::DeleteFile => "tools.deleteFile(args: { path: string }): Promise<any>",
            Self::MoveFile => "tools.moveFile(args: { from: string, to: string }): Promise<any>",
            Self::RunPreset => {
                "tools.runPreset(args: { preset: string, args?: string[] }): Promise<any>"
            }
            Self::PublishPr => {
                "tools.publishPr(args: { commitMessage: string, title: string, body?: string, branchName?: string, baseBranch?: string, draft?: boolean }): Promise<any>"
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
                "Outline a source file's symbols (functions, types, methods) with line ranges"
            }
            Self::FindSymbols => {
                "Find symbol definitions by name across workspace files, served from the read cache"
            }
            Self::ListFiles => "List workspace files optionally filtered by path or glob",
            Self::ReadSkill => "Read an explicit named skill document on demand",
            Self::ReadSpill => "Read line ranges from a spilled tool output in this session",
            Self::GitStatus => {
                "Show git working tree status (read-only, runs directly in the broker)"
            }
            Self::GitDiff => {
                "Show git diff of the working tree or index (read-only, optional path, staged or base revision)"
            }
            Self::GitLog => "Show recent git commits (read-only, optional limit or path)",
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
        }
    }

    /// Returns whether this built-in tool is allowed to be exposed under `profile`.
    ///
    /// Fail-closed: file mutation and PR publishing tools are only exposed under
    /// [`PolicyProfile::Editor`]. `readFiles` is a read primitive, so every profile that may
    /// already call `readFile` may call it too, and the read-only git inspection tools add no
    /// write capability.
    pub fn is_allowed_in_profile(self, profile: PolicyProfile) -> bool {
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
            | Self::RunPreset => true,
            Self::ApplyPatch
            | Self::EditFile
            | Self::WriteFile
            | Self::DeleteFile
            | Self::MoveFile
            | Self::PublishPr => {
                matches!(profile, PolicyProfile::Editor)
            }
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

/// Response payload for `search_tools` (capped at [`MAX_SEARCH_RESULTS`] = 8 hits).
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
    format!("tools.runPreset(args: {{ preset: {preset_type}, args?: string[] }}): Promise<any>")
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
            let allowed = builtin.is_allowed_in_profile(profile);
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
        let terms: Vec<String> = req
            .query
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();

        let mut scored: Vec<(u32, &ToolEntry)> = self
            .entries
            .values()
            .filter(|entry| entry.allowed)
            .filter(|entry| req.namespace.is_none_or(|ns| entry.namespace == ns))
            .filter_map(|entry| {
                if terms.is_empty() {
                    return Some((1, entry));
                }
                let name_lower = entry.qualified_name.to_ascii_lowercase();
                let sig_lower = entry.ts_signature.to_ascii_lowercase();
                let summary_lower = entry.summary.to_ascii_lowercase();

                let mut score: u32 = 0;
                for term in &terms {
                    if name_lower == *term {
                        score += 100;
                    } else if name_lower.contains(term) {
                        score += 40;
                    } else if sig_lower.contains(term) {
                        score += 20;
                    } else if summary_lower.contains(term) {
                        score += 10;
                    } else {
                        return None;
                    }
                }
                Some((score, entry))
            })
            .collect();

        // Deterministic sort: highest score first, then lexicographical by qualified_name.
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
            allow_network: false,
            presets: PresetsConfig::default(),
            mcp_allowlist: std::collections::BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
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
            "tools.gitDiff(args?: { path?: string, staged?: boolean, base?: string }): Promise<any>"
        );

        let log = search(&scout, "gitLog");
        let hit = log
            .tools
            .iter()
            .find(|hit| hit.name == "tools.gitLog")
            .expect("gitLog is listed");
        assert_eq!(
            hit.signature,
            "tools.gitLog(args?: { limit?: number, path?: string }): Promise<any>"
        );

        let status = search(&scout, "gitStatus");
        let hit = status
            .tools
            .iter()
            .find(|hit| hit.name == "tools.gitStatus")
            .expect("gitStatus is listed");
        assert_eq!(hit.signature, "tools.gitStatus(): Promise<any>");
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
            "tools.getOutline(args: { path: string }): Promise<any>"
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
}
