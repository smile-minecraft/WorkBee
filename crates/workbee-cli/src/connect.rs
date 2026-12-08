//! `workbee connect`: wire a main agent (Claude Code, Codex CLI, Cursor) to this WorkBee.
//!
//! The default run only prints the MCP configuration each detected agent needs and the file it\n//! belongs in. `--write` backs the target file up and adds only the `workbee` entry — every\n//! other byte of the file is preserved by construction (JSON entries are inserted/removed\n//! textually, never re-serialised) — and `--remove` takes the entry back out. All paths are\n//! anchored at the user's home directory so tests can run against a temporary HOME.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use workbee_core::EnvOverrides;

/// Dispatch-guide skill template shipped inside the binary (`assets/workbee-swarm/SKILL.md`).
pub const DISPATCH_GUIDE_SKILL: &str = include_str!("../assets/workbee-swarm/SKILL.md");

/// What `workbee connect` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConnectOptions {
    /// Write the entry into each detected agent's configuration (backup first).
    pub write: bool,
    /// Remove the entry from each detected agent's configuration.
    pub remove: bool,
    /// Also install the dispatch-guide skill (only meaningful together with `--write`).
    pub install_skill: bool,
    /// Print the Windows-side bridge JSON (`wsl.exe` launching this binary inside WSL2)
    /// instead of the local agent report. Outer `None` means `--wsl` was not given;
    /// `Some(None)` is a bare `--wsl` (the distro is resolved from `WSL_DISTRO_NAME`,
    /// then omitted when unknown); `Some(Some(name))` pins the requested distro.
    pub wsl_distro: Option<Option<String>>,
}

/// On-disk shape of one agent's MCP configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpFileKind {
    /// JSON with a top-level `mcpServers` object (Claude Code, Cursor).
    JsonMcpServers,
    /// TOML with `[mcp_servers.<name>]` tables (Codex CLI).
    TomlMcpServers,
}

/// One main agent `workbee connect` knows how to configure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTarget {
    /// Display name (`Claude Code`, `Codex CLI`, `Cursor`).
    pub name: &'static str,
    /// Executable names that betray an installation when found on `PATH`.
    pub binaries: &'static [&'static str],
    /// Configuration file the `workbee` entry belongs in (under `$HOME`).
    pub config_path: PathBuf,
    /// Shape of that configuration file.
    pub kind: McpFileKind,
    /// Whether any sign of the agent was found under `$HOME` or on `PATH`.
    pub detected: bool,
    /// Where the dispatch-guide skill installs for this agent, when it supports one.
    pub skill_path: Option<PathBuf>,
}

/// Agents `connect` does not write files for; their MCP setup is printed as manual guidance.
const MANUAL_AGENTS: &[(&str, &str)] = &[
    (
        "Gemini CLI",
        "add the printed `workbee` entry to its MCP settings (usually `~/.gemini/settings.json`, key `mcpServers`)",
    ),
    (
        "OpenCode",
        "add it under the `mcp` key of `~/.config/opencode/opencode.json` as a local server running `workbee mcp`",
    ),
    (
        "Pi",
        "add it to the MCP configuration your Pi profile loads, as a stdio server running `workbee mcp`",
    ),
    (
        "VS Code",
        "add it under the `servers` key of `.vscode/mcp.json` in the project root, as a stdio server running `workbee mcp`",
    ),
];

/// The MCP server entry `connect` adds for this executable.
fn workbee_entry_json(executable: &str) -> serde_json::Value {
    serde_json::json!({ "command": executable, "args": ["mcp"] })
}

/// Resolves the WSL distro for `--wsl`: an explicit non-empty `--wsl <DISTRO>` wins, then
/// `WSL_DISTRO_NAME` (which wsl.exe sets inside the distro), then `None` (the Windows side
/// falls back to its default distro).
fn resolve_wsl_distro(requested: Option<&str>, env_distro: Option<&str>) -> Option<String> {
    requested
        .filter(|name| !name.trim().is_empty())
        .or_else(|| env_distro.filter(|name| !name.trim().is_empty()))
        .map(str::to_string)
}

/// The bridge JSON `workbee connect --wsl` prints for a Windows-side main agent.
///
/// `command` is `wsl.exe` and `args` invoke this binary by its absolute WSL path directly:
/// the MCP entry runs `<exe> mcp` (the same spawn shape as [`workbee_entry_json`]), and the
/// ACP entry runs `<exe>` with no further args, because ACP v1 over stdio is the
/// no-argument mode. The bridge deliberately never routes through `bash -lc`: an
/// interactive login shell sources `.bashrc`, and anything it prints would corrupt the
/// stdio JSON-RPC stream, so `wsl.exe -- <exe>` execs the binary with stdio untouched.
pub fn wsl_bridge_config(executable: &str, distro: Option<&str>) -> serde_json::Value {
    let exe = absolute_executable(executable);
    let mut prefix: Vec<String> = Vec::new();
    if let Some(distro) = distro.filter(|name| !name.trim().is_empty()) {
        prefix.push("-d".to_string());
        prefix.push(distro.to_string());
    }
    prefix.push("--".to_string());
    let mut mcp_args = prefix.clone();
    mcp_args.push(exe.clone());
    mcp_args.push("mcp".to_string());
    let mut acp_args = prefix;
    acp_args.push(exe);
    serde_json::json!({
        "mcpServers": { "workbee": { "command": "wsl.exe", "args": mcp_args } },
        "agents": { "workbee": { "command": "wsl.exe", "args": acp_args } },
    })
}

/// `executable` as an absolute path (a relative input is anchored at the working
/// directory), so the printed bridge never depends on the Windows side's `PATH`.
fn absolute_executable(executable: &str) -> String {
    let path = Path::new(executable);
    if path.is_absolute() {
        path.display().to_string()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path).display().to_string())
            .unwrap_or_else(|_| executable.to_string())
    }
}

/// Detects the supported main agents under `home` (plus the injected `PATH` directories).
///
/// Detection is purely presence-based: the agent's config path or its config directory exists,\n/// or one of its binaries is on `PATH`. Tests inject a temporary home and a fake bin directory.
pub fn detect_agents(home: &Path, path_dirs: &[PathBuf]) -> Vec<AgentTarget> {
    let mut targets = Vec::with_capacity(3);
    let mut push = |name: &'static str,
                    binaries: &'static [&'static str],
                    config_path: PathBuf,
                    kind: McpFileKind,
                    marker_dir: PathBuf,
                    skill_path: Option<PathBuf>| {
        let detected = config_path.exists()
            || marker_dir.exists()
            || binaries.iter().any(|binary| on_path(binary, path_dirs));
        targets.push(AgentTarget {
            name,
            binaries,
            config_path,
            kind,
            detected,
            skill_path,
        });
    };
    push(
        "Claude Code",
        &["claude"],
        home.join(".claude.json"),
        McpFileKind::JsonMcpServers,
        home.join(".claude"),
        Some(home.join(".claude/skills/workbee-swarm/SKILL.md")),
    );
    push(
        "Codex CLI",
        &["codex"],
        home.join(".codex/config.toml"),
        McpFileKind::TomlMcpServers,
        home.join(".codex"),
        Some(home.join(".codex/skills/workbee-swarm/SKILL.md")),
    );
    push(
        "Cursor",
        &["cursor"],
        home.join(".cursor/mcp.json"),
        McpFileKind::JsonMcpServers,
        home.join(".cursor"),
        Some(home.join(".cursor/rules/workbee-swarm.mdc")),
    );
    targets
}

fn on_path(binary: &str, path_dirs: &[PathBuf]) -> bool {
    path_dirs.iter().any(|dir| dir.join(binary).is_file())
}

/// Runs `workbee connect` against the process environment and prints the report.
pub fn run(options: ConnectOptions) -> ExitCode {
    let env = EnvOverrides::from_process_env();
    let Some(home) = env.home_dir.clone() else {
        eprintln!("workbee: no home directory could be resolved");
        return ExitCode::FAILURE;
    };
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    let executable = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "workbee".to_string());
    match execute(&home, &path_dirs, &executable, &options) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("workbee: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Builds the `connect` report, applying `--write`/`--remove` file changes when asked.
///
/// Returns one printable line per finding; preview mode writes nothing at all.
pub fn execute(
    home: &Path,
    path_dirs: &[PathBuf],
    executable: &str,
    options: &ConnectOptions,
) -> Result<Vec<String>, String> {
    if let Some(requested) = &options.wsl_distro {
        // Bridge mode only prints JSON; it never writes a file on either side of the
        // WSL boundary (pasting it into the Windows-side agent config is the operator's
        // step, not this command's).
        let distro = resolve_wsl_distro(
            requested.as_deref(),
            std::env::var("WSL_DISTRO_NAME").ok().as_deref(),
        );
        let json = serde_json::to_string_pretty(&wsl_bridge_config(executable, distro.as_deref()))
            .map_err(|err| err.to_string())?;
        return Ok(json.lines().map(str::to_string).collect());
    }
    let targets = detect_agents(home, path_dirs);
    let mut lines = Vec::new();
    for target in &targets {
        let state = if target.detected {
            "detected"
        } else {
            "not detected"
        };
        lines.push(format!(
            "{} ({state}): {}",
            target.name,
            target.config_path.display()
        ));
        if options.write && !options.remove {
            if !target.detected {
                lines.push(format!(
                    "  skipped: no sign of {} under {} or on PATH; add this manually: {}",
                    target.name,
                    home.display(),
                    snippet_for(target, executable)
                ));
                continue;
            }
            let outcome = upsert_workbee_entry(&target.config_path, target.kind, executable)?;
            lines.push(format!("  {}", outcome.describe(&target.config_path)));
            if options.install_skill
                && let Some(skill_path) = &target.skill_path
            {
                let outcome = install_skill(skill_path)?;
                lines.push(format!("  skill: {}", outcome.describe(skill_path)));
            }
        } else if options.remove {
            if !target.config_path.exists() {
                lines.push("  no configuration file; nothing to remove".to_string());
                continue;
            }
            let outcome = remove_workbee_entry(&target.config_path, target.kind)?;
            lines.push(format!("  {}", outcome.describe(&target.config_path)));
        } else {
            lines.push(format!("  add: {}", snippet_for(target, executable)));
            if let Some(skill_path) = &target.skill_path {
                lines.push(format!(
                    "  dispatch-guide skill would install to: {} (pass --write --install-skill)",
                    skill_path.display()
                ));
            }
        }
    }
    lines.push("Other main agents (manual setup):".to_string());
    for (name, guidance) in MANUAL_AGENTS {
        lines.push(format!(
            "  {name}: {guidance}; entry: {}",
            json_entry(executable)
        ));
    }
    if options.write && !options.remove {
        lines.push(
            "workbee: restart the main agent so it picks up the workbee MCP server; \
             dispatch bees with bee_spawn and converge with bee_status"
                .to_string(),
        );
    } else if options.remove {
        lines.push("workbee: the workbee entry was removed; restart the main agent.".to_string());
    } else {
        lines.push(
            "workbee: preview only — nothing was written; re-run with --write to apply".to_string(),
        );
    }
    Ok(lines)
}

fn json_entry(executable: &str) -> String {
    workbee_entry_json(executable).to_string()
}

fn snippet_for(target: &AgentTarget, executable: &str) -> String {
    match target.kind {
        McpFileKind::JsonMcpServers => {
            format!(
                "\"mcpServers\": {{ \"workbee\": {} }}",
                json_entry(executable)
            )
        }
        McpFileKind::TomlMcpServers => format!(
            "[mcp_servers.workbee]\ncommand = {}\nargs = [\"mcp\"]",
            serde_json::to_string(executable).unwrap_or_else(|_| "\"workbee\"".to_string())
        ),
    }
}

/// What one file mutation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectOutcome {
    /// `true` when the file bytes changed.
    pub changed: bool,
    /// `true` when the file did not exist and was created.
    pub created: bool,
    /// Backup written before the change, when the replaced file existed.
    pub backup: Option<PathBuf>,
}

impl ConnectOutcome {
    /// One-line human description for the report.
    pub fn describe(&self, path: &Path) -> String {
        if !self.changed {
            return format!("{}: unchanged", path.display());
        }
        let verb = if self.created { "created" } else { "updated" };
        match &self.backup {
            Some(backup) => format!("{verb} {} (backup: {})", path.display(), backup.display()),
            None => format!("{verb} {}", path.display()),
        }
    }
}

/// Copies `path` to `<path>.bak` (first free suffix) and returns the backup path.
fn backup_file(path: &Path) -> Result<PathBuf, String> {
    let mut candidate = PathBuf::from(format!("{}.bak", path.display()));
    let mut suffix = 1u32;
    while candidate.exists() {
        candidate = PathBuf::from(format!("{}.bak.{suffix}", path.display()));
        suffix += 1;
    }
    std::fs::copy(path, &candidate)
        .map_err(|err| format!("could not back up {}: {err}", path.display()))?;
    Ok(candidate)
}

fn write_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("could not create {}: {err}", parent.display()))?;
    }
    std::fs::write(path, content)
        .map_err(|err| format!("could not write {}: {err}", path.display()))
}

/// Writes the dispatch-guide skill template to `path`, backing up any previous file.
fn install_skill(path: &Path) -> Result<ConnectOutcome, String> {
    if path.exists() {
        let existing = std::fs::read_to_string(path)
            .map_err(|err| format!("could not read {}: {err}", path.display()))?;
        if existing == DISPATCH_GUIDE_SKILL {
            return Ok(ConnectOutcome {
                changed: false,
                created: false,
                backup: None,
            });
        }
        let backup = backup_file(path)?;
        write_file(path, DISPATCH_GUIDE_SKILL)?;
        return Ok(ConnectOutcome {
            changed: true,
            created: false,
            backup: Some(backup),
        });
    }
    write_file(path, DISPATCH_GUIDE_SKILL)?;
    Ok(ConnectOutcome {
        changed: true,
        created: true,
        backup: None,
    })
}

/// Adds (or replaces) the `workbee` MCP entry in `path`, backing up an existing file first.
pub fn upsert_workbee_entry(
    path: &Path,
    kind: McpFileKind,
    executable: &str,
) -> Result<ConnectOutcome, String> {
    let exists = path.exists();
    let original = if exists {
        std::fs::read_to_string(path)
            .map_err(|err| format!("could not read {}: {err}", path.display()))?
    } else {
        String::new()
    };
    let updated = match kind {
        McpFileKind::JsonMcpServers => json_upsert(&original, executable)?,
        McpFileKind::TomlMcpServers => toml_upsert(&original, executable)?,
    };
    if exists && updated == original {
        return Ok(ConnectOutcome {
            changed: false,
            created: false,
            backup: None,
        });
    }
    let backup = if exists {
        Some(backup_file(path)?)
    } else {
        None
    };
    write_file(path, &updated)?;
    Ok(ConnectOutcome {
        changed: true,
        created: !exists,
        backup,
    })
}

/// Removes the `workbee` MCP entry from `path`, backing up an existing file first.
pub fn remove_workbee_entry(path: &Path, kind: McpFileKind) -> Result<ConnectOutcome, String> {
    if !path.exists() {
        return Ok(ConnectOutcome {
            changed: false,
            created: false,
            backup: None,
        });
    }
    let original = std::fs::read_to_string(path)
        .map_err(|err| format!("could not read {}: {err}", path.display()))?;
    let updated = match kind {
        McpFileKind::JsonMcpServers => json_remove(&original)?,
        McpFileKind::TomlMcpServers => toml_remove(&original),
    };
    if updated == original {
        return Ok(ConnectOutcome {
            changed: false,
            created: false,
            backup: None,
        });
    }
    let backup = backup_file(path)?;
    write_file(path, &updated)?;
    Ok(ConnectOutcome {
        changed: true,
        created: false,
        backup: Some(backup),
    })
}

// ---------------------------------------------------------------------------------------------
// JSON `mcpServers` editing. Entries are inserted/removed textually so every other byte of the
// user's file survives untouched; the result is re-parsed before anything is written.
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct JsonEntry {
    key: String,
    key_start: usize,
    value_start: usize,
    value_end: usize,
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn scan_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

fn matching_close(bytes: &[u8], open: usize) -> Option<usize> {
    let (open_b, close_b) = match bytes.get(open) {
        Some(b'{') => (b'{', b'}'),
        Some(b'[') => (b'[', b']'),
        _ => return None,
    };
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => i = scan_string(bytes, i)?,
            c if c == open_b => {
                depth += 1;
                i += 1;
            }
            c if c == close_b => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn scan_value_end(bytes: &[u8], start: usize, limit: usize) -> Option<usize> {
    match bytes.get(start) {
        Some(b'{') | Some(b'[') => matching_close(bytes, start).map(|close| close + 1),
        Some(b'"') => scan_string(bytes, start),
        _ => {
            let mut i = start;
            while i < limit && bytes[i] != b',' {
                i += 1;
            }
            Some(i)
        }
    }
}

/// Entries of the JSON object whose braces span `open..=close`.
fn object_entries(bytes: &[u8], open: usize, close: usize) -> Result<Vec<JsonEntry>, String> {
    let mut entries = Vec::new();
    let mut i = open + 1;
    loop {
        i = skip_ws(bytes, i);
        if i >= close {
            return Ok(entries);
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        let key_start = i;
        let key_end =
            scan_string(bytes, i).ok_or_else(|| "malformed JSON object key".to_string())?;
        let key: String = serde_json::from_slice(&bytes[key_start..key_end])
            .map_err(|err| format!("malformed JSON object key: {err}"))?;
        i = skip_ws(bytes, key_end);
        if bytes.get(i) != Some(&b':') {
            return Err("malformed JSON object: expected ':'".to_string());
        }
        i = skip_ws(bytes, i + 1);
        let value_start = i;
        let value_end =
            scan_value_end(bytes, i, close).ok_or_else(|| "malformed JSON value".to_string())?;
        entries.push(JsonEntry {
            key,
            key_start,
            value_start,
            value_end,
        });
        i = value_end;
    }
}

fn top_object(text: &str) -> Result<(usize, usize), String> {
    let bytes = text.as_bytes();
    let open = skip_ws(bytes, 0);
    if bytes.get(open) != Some(&b'{') {
        return Err("the configuration's top level is not a JSON object".to_string());
    }
    let close = matching_close(bytes, open).ok_or_else(|| "unbalanced JSON object".to_string())?;
    Ok((open, close))
}

/// Removes one entry (plus exactly one adjacent comma) from `text`.
fn remove_json_entry(text: &str, entry: &JsonEntry, entries: &[JsonEntry]) -> String {
    let bytes = text.as_bytes();
    let is_first = entries
        .first()
        .is_some_and(|first| first.key_start == entry.key_start);
    let (start, end) = if !is_first {
        // The comma separating this entry from its predecessor goes with it.
        let mut i = entry.key_start;
        while i > 0 && bytes[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        let comma = i.saturating_sub(1);
        (comma, entry.value_end)
    } else if entries.len() > 1 {
        // First of several: drop the trailing comma instead.
        let mut i = entry.value_end;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let end = if bytes.get(i) == Some(&b',') {
            i + 1
        } else {
            entry.value_end
        };
        (entry.key_start, end)
    } else {
        (entry.key_start, entry.value_end)
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..start]);
    out.push_str(&text[end..]);
    out
}

/// Inserts `entry_text` as a new member of the object closing at `close`.
fn insert_json_entry(text: &str, close: usize, entry_text: &str, object_empty: bool) -> String {
    let insertion = if object_empty {
        entry_text.to_string()
    } else {
        format!(", {entry_text}")
    };
    let mut out = String::with_capacity(text.len() + insertion.len());
    out.push_str(&text[..close]);
    out.push_str(&insertion);
    out.push_str(&text[close..]);
    out
}

fn json_upsert(original: &str, executable: &str) -> Result<String, String> {
    let entry_value = workbee_entry_json(executable);
    if original.trim().is_empty() {
        let created = serde_json::json!({ "mcpServers": { "workbee": entry_value } });
        let mut text = serde_json::to_string_pretty(&created).map_err(|err| err.to_string())?;
        text.push('\n');
        return Ok(text);
    }
    serde_json::from_str::<serde_json::Value>(original).map_err(|err| {
        format!("the configuration is not valid JSON ({err}); refusing to edit it")
    })?;
    let mut text = original.to_string();
    // Replace any existing workbee entry: remove first, then insert the fresh one.
    if let Some((_, _, entry, entries)) = locate_mcp_entry(&text, "workbee")? {
        text = remove_json_entry(&text, &entry, &entries);
    }
    let entry_text = format!("\"workbee\": {entry_value}");
    if let Some((open, close)) = locate_mcp_object(&text)? {
        let entries = object_entries(text.as_bytes(), open, close)?;
        text = insert_json_entry(&text, close, &entry_text, entries.is_empty());
    } else {
        let (open, close) = top_object(&text)?;
        let entries = object_entries(text.as_bytes(), open, close)?;
        let servers = format!(
            "\"mcpServers\": {}",
            serde_json::json!({ "workbee": entry_value })
        );
        text = insert_json_entry(&text, close, &servers, entries.is_empty());
    }
    serde_json::from_str::<serde_json::Value>(&text)
        .map_err(|err| format!("internal error: edited JSON does not parse ({err})"))?;
    Ok(text)
}

fn json_remove(original: &str) -> Result<String, String> {
    if original.trim().is_empty() {
        return Ok(original.to_string());
    }
    let Some((_, _, entry, entries)) = locate_mcp_entry(original, "workbee")? else {
        return Ok(original.to_string());
    };
    let text = remove_json_entry(original, &entry, &entries);
    serde_json::from_str::<serde_json::Value>(&text)
        .map_err(|err| format!("internal error: edited JSON does not parse ({err})"))?;
    Ok(text)
}

/// Spans of the top-level `mcpServers` object, when present.
fn locate_mcp_object(text: &str) -> Result<Option<(usize, usize)>, String> {
    let (open, close) = top_object(text)?;
    let entries = object_entries(text.as_bytes(), open, close)?;
    let Some(entry) = entries.iter().find(|entry| entry.key == "mcpServers") else {
        return Ok(None);
    };
    if text.as_bytes().get(entry.value_start) != Some(&b'{') {
        return Err("`mcpServers` is not a JSON object; refusing to edit it".to_string());
    }
    let end = matching_close(text.as_bytes(), entry.value_start)
        .ok_or_else(|| "unbalanced `mcpServers` object".to_string())?;
    Ok(Some((entry.value_start, end)))
}

/// A located `mcpServers` object span, its `workbee` entry, and all sibling entries.
type LocatedEntry = (usize, usize, JsonEntry, Vec<JsonEntry>);

/// The `workbee` entry inside `mcpServers`, with its sibling entries, when present.
fn locate_mcp_entry(text: &str, key: &str) -> Result<Option<LocatedEntry>, String> {
    let Some((open, close)) = locate_mcp_object(text)? else {
        return Ok(None);
    };
    let entries = object_entries(text.as_bytes(), open, close)?;
    let entry = entries.iter().find(|entry| entry.key == key).cloned();
    Ok(entry.map(|entry| (open, close, entry, entries)))
}

// ---------------------------------------------------------------------------------------------
// TOML `[mcp_servers.workbee]` editing (Codex CLI): append-or-replace one section, textually.
// ---------------------------------------------------------------------------------------------

const TOML_SECTION: &str = "[mcp_servers.workbee]";

fn toml_section_span(text: &str) -> Option<(usize, usize)> {
    let mut section_start: Option<usize> = None;
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if let Some(start) = section_start
            && trimmed.starts_with('[')
            && trimmed.ends_with(']')
        {
            return Some((start, offset));
        }
        if section_start.is_none() && trimmed == TOML_SECTION {
            section_start = Some(offset);
        }
        offset += line.len();
    }
    section_start.map(|start| (start, text.len()))
}

/// Widens a section removal over the single blank separator line an upsert added before it.
fn adjust_section_start(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    if start >= 2 && bytes[start - 1] == b'\n' && bytes[start - 2] == b'\n' {
        start - 1
    } else {
        start
    }
}

fn toml_remove(original: &str) -> String {
    match toml_section_span(original) {
        Some((start, end)) => {
            let adjusted = adjust_section_start(original, start);
            let mut out = String::with_capacity(original.len());
            out.push_str(&original[..adjusted]);
            out.push_str(&original[end..]);
            out
        }
        None => original.to_string(),
    }
}

fn toml_upsert(original: &str, executable: &str) -> Result<String, String> {
    let quoted = serde_json::to_string(executable).unwrap_or_else(|_| "\"workbee\"".to_string());
    let block = format!("{TOML_SECTION}\ncommand = {quoted}\nargs = [\"mcp\"]\n");
    let base = toml_remove(original);
    let out = if base.is_empty() {
        block
    } else if base.ends_with("\n\n") {
        format!("{base}{block}")
    } else if base.ends_with('\n') {
        format!("{base}\n{block}")
    } else {
        format!("{base}\n\n{block}")
    };
    toml::from_str::<toml::Value>(&out)
        .map_err(|err| format!("internal error: edited TOML does not parse ({err})"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const EXE: &str = "/usr/local/bin/workbee";

    #[test]
    fn wsl_bridge_uses_wsl_exe_dash_d_and_absolute_path() {
        let bridge = wsl_bridge_config(EXE, Some("Ubuntu-24.04"));
        let mcp = &bridge["mcpServers"]["workbee"];
        assert_eq!(mcp["command"], "wsl.exe");
        assert_eq!(
            mcp["args"],
            serde_json::json!(["-d", "Ubuntu-24.04", "--", EXE, "mcp"])
        );
        let acp = &bridge["agents"]["workbee"];
        assert_eq!(acp["command"], "wsl.exe");
        assert_eq!(
            acp["args"],
            serde_json::json!(["-d", "Ubuntu-24.04", "--", EXE])
        );
    }

    #[test]
    fn wsl_bridge_omits_dash_d_without_a_distro_and_never_uses_bash() {
        let bridge = wsl_bridge_config(EXE, None);
        for entry in [
            &bridge["mcpServers"]["workbee"],
            &bridge["agents"]["workbee"],
        ] {
            let args: Vec<&str> = entry["args"]
                .as_array()
                .expect("args")
                .iter()
                .map(|arg| arg.as_str().expect("arg"))
                .collect();
            assert!(!args.contains(&"-d"), "{args:?}");
            assert!(!args.iter().any(|arg| arg.contains("bash")), "{args:?}");
            assert!(args.iter().any(|arg| arg.starts_with('/')), "{args:?}");
        }
    }

    #[test]
    fn wsl_distro_resolution_prefers_explicit_then_env() {
        assert_eq!(
            resolve_wsl_distro(Some("Debian"), Some("Ubuntu")).as_deref(),
            Some("Debian")
        );
        assert_eq!(
            resolve_wsl_distro(None, Some("Ubuntu")).as_deref(),
            Some("Ubuntu")
        );
        assert_eq!(
            resolve_wsl_distro(Some(""), Some("Ubuntu")).as_deref(),
            Some("Ubuntu")
        );
        assert_eq!(resolve_wsl_distro(None, None), None);
    }

    fn home_with_claude_json(content: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempdir().expect("tmp");
        let path = tmp.path().join(".claude.json");
        std::fs::write(&path, content).expect("write fixture");
        (tmp, path)
    }

    #[test]
    fn preview_prints_targets_and_writes_nothing() {
        let original =
            "{\"mcpServers\":{\"other\":{\"command\":\"x\",\"args\":[]}},\"theme\":\"dark\"}\n";
        let (tmp, path) = home_with_claude_json(original);
        let lines = execute(tmp.path(), &[], EXE, &ConnectOptions::default()).expect("preview");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), original);
        assert!(
            !PathBuf::from(format!("{}.bak", path.display())).exists(),
            "preview must not back up or write"
        );
        let joined = lines.join("\n");
        assert!(joined.contains("Claude Code (detected)"), "{joined}");
        assert!(joined.contains(".claude.json"), "{joined}");
        assert!(joined.contains("preview only"), "{joined}");
        // Undetected agents are reported, not silently skipped.
        assert!(joined.contains("Codex CLI (not detected)"), "{joined}");
        assert!(joined.contains("manual setup"), "{joined}");
    }

    #[test]
    fn write_then_remove_restores_a_json_file_byte_for_byte() {
        let original =
            "{\"mcpServers\":{\"other\":{\"command\":\"x\",\"args\":[]}},\"theme\":\"dark\"}\n";
        let (tmp, path) = home_with_claude_json(original);
        let outcome = upsert_workbee_entry(&path, McpFileKind::JsonMcpServers, EXE).expect("write");
        assert!(outcome.changed && !outcome.created);
        let backup = outcome.backup.expect("backup before write");
        assert_eq!(std::fs::read_to_string(&backup).expect("backup"), original);

        let written = std::fs::read_to_string(&path).expect("read");
        let parsed: serde_json::Value = serde_json::from_str(&written).expect("valid JSON");
        assert_eq!(parsed["mcpServers"]["workbee"]["command"], EXE);
        assert_eq!(parsed["mcpServers"]["other"]["command"], "x");
        assert_eq!(parsed["theme"], "dark");

        let outcome = remove_workbee_entry(&path, McpFileKind::JsonMcpServers).expect("remove");
        assert!(outcome.changed);
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            original,
            "remove must restore the pre-write bytes"
        );
        // Removing again is a no-op, not an error.
        let outcome =
            remove_workbee_entry(&path, McpFileKind::JsonMcpServers).expect("remove again");
        assert!(!outcome.changed);
        let _ = tmp;
    }

    #[test]
    fn write_replaces_a_stale_workbee_entry_and_creates_missing_files() {
        let (tmp, path) = home_with_claude_json(
            "{\"mcpServers\":{\"workbee\":{\"command\":\"/old/workbee\",\"args\":[]}}}\n",
        );
        upsert_workbee_entry(&path, McpFileKind::JsonMcpServers, EXE).expect("replace");
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("JSON");
        assert_eq!(parsed["mcpServers"]["workbee"]["command"], EXE);
        assert_eq!(parsed["mcpServers"].as_object().expect("servers").len(), 1);

        // A missing Cursor config is created with just the workbee entry.
        let cursor_path = tmp.path().join(".cursor/mcp.json");
        let outcome =
            upsert_workbee_entry(&cursor_path, McpFileKind::JsonMcpServers, EXE).expect("create");
        assert!(outcome.created && outcome.backup.is_none());
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cursor_path).expect("read"))
                .expect("JSON");
        assert_eq!(
            parsed["mcpServers"]["workbee"]["args"],
            serde_json::json!(["mcp"])
        );

        // And a file without mcpServers gains one without disturbing other keys.
        let other = tmp.path().join(".claude.json");
        std::fs::write(&other, "{\"theme\":\"dark\"}\n").expect("fixture");
        upsert_workbee_entry(&other, McpFileKind::JsonMcpServers, EXE).expect("add servers");
        let raw = std::fs::read_to_string(&other).expect("read");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("JSON");
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["mcpServers"]["workbee"]["command"], EXE);
        remove_workbee_entry(&other, McpFileKind::JsonMcpServers).expect("remove servers");
        let restored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&other).expect("read")).expect("JSON");
        assert!(
            restored.get("mcpServers").is_none_or(|servers| {
                servers
                    .as_object()
                    .is_some_and(|servers| servers.is_empty())
            }),
            "{restored}"
        );
    }

    #[test]
    fn toml_write_then_remove_restores_the_codex_config() {
        let tmp = tempdir().expect("tmp");
        let dir = tmp.path().join(".codex");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("config.toml");
        let original = "model = \"gpt-x\"\nnotify = [\"echo\", \"hi\"]\n";
        std::fs::write(&path, original).expect("fixture");

        let outcome = upsert_workbee_entry(&path, McpFileKind::TomlMcpServers, EXE).expect("write");
        assert!(outcome.changed);
        assert!(outcome.backup.expect("backup").exists());
        let written = std::fs::read_to_string(&path).expect("read");
        let parsed: toml::Value = toml::from_str(&written).expect("valid TOML");
        assert_eq!(
            parsed["mcp_servers"]["workbee"]["command"].as_str(),
            Some(EXE)
        );
        assert_eq!(parsed["model"].as_str(), Some("gpt-x"));

        remove_workbee_entry(&path, McpFileKind::TomlMcpServers).expect("remove");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            original,
            "remove must restore the pre-write bytes"
        );
        let _ = tmp;
    }

    #[test]
    fn detection_uses_the_injected_path_dirs_and_installs_the_skill() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        std::fs::write(bin.join("cursor"), "#!/bin/sh\n").expect("fake cursor");

        let targets = detect_agents(&home, &[bin]);
        let cursor = targets
            .iter()
            .find(|target| target.name == "Cursor")
            .expect("cursor");
        assert!(cursor.detected, "PATH presence must count as installed");
        let claude = targets
            .iter()
            .find(|target| target.name == "Claude Code")
            .expect("claude");
        assert!(!claude.detected);

        // --write --install-skill lands the shipped template verbatim.
        std::fs::create_dir_all(home.join(".claude")).expect("mkdir");
        let lines = execute(
            &home,
            &[],
            EXE,
            &ConnectOptions {
                write: true,
                remove: false,
                install_skill: true,
                wsl_distro: None,
            },
        )
        .expect("write");
        let joined = lines.join("\n");
        assert!(joined.contains("skill:"), "{joined}");
        let skill = home.join(".claude/skills/workbee-swarm/SKILL.md");
        assert_eq!(
            std::fs::read_to_string(&skill).expect("skill"),
            DISPATCH_GUIDE_SKILL
        );
    }

    #[test]
    fn the_dispatch_guide_covers_when_to_delegate_and_when_not_to() {
        for expected in [
            "name: workbee-swarm",
            "bee_spawn",
            "bee_status",
            "scopePaths",
            "scout",
            "editor",
            "verifier",
            "One- or two-line",
        ] {
            assert!(
                DISPATCH_GUIDE_SKILL.contains(expected),
                "skill template must mention {expected}"
            );
        }
    }
}
