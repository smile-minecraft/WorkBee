//! Per-connection ACP session registry and the broker links it drives.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use workbee_broker::protocol::{CancelSessionParams, SessionStatus, SpawnTask};
use workbee_broker::{BrokerClient, BrokerError, BrokerLauncher};
use workbee_core::{
    Budget, PolicyProfile, StopReason as BrokerStopReason, TranscriptEntry, TranscriptRole,
    WorkbeeConfig,
};

use crate::directive::{PromptDirective, narrow_scope, parse_prompt};
use crate::error::{AcpError, auth_required_message};
use crate::options::{
    AcpDefaults, ResolvedSession, SessionOptions, SessionSettings, resolve_session, validate_skills,
};

/// Everything `session/new` asked for, kept raw so every later change re-runs the full
/// validation instead of patching an already resolved session.
#[derive(Debug, Clone)]
pub struct SessionRequest {
    /// Working directory exactly as the client sent it.
    pub cwd: PathBuf,
    /// Parsed `_meta.workbee` options (tracking fields are updated by prompt directives).
    pub options: SessionOptions,
    /// Number of client-offered `mcpServers` (reported only).
    pub mcp_servers: usize,
    /// Optional per-session system instructions supplied via ACP `session/new.systemPrompt`.
    pub system_prompt_append: Option<String>,
    /// Validated additional read-only roots supplied via ACP `session/new.additionalDirectories`.
    pub additional_directories: Vec<PathBuf>,
}

/// A config option change requested through `session/set_config_option`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigChange {
    /// Switch the unified read-only switch (`readOnly` config option).
    ReadOnly(bool),
    /// Deprecated `profile` config option; folds into [`ConfigChange::ReadOnly`].
    Profile(PolicyProfile),
    /// Switch the execution budget preset.
    Budget(Budget),
    /// Toggle whether the session may publish through `tools.publishPr`.
    AllowPublishPr(bool),
}

/// One ACP session and the broker run it is currently driving.
#[derive(Debug)]
struct SessionEntry {
    request: SessionRequest,
    settings: SessionSettings,
    resolved: ResolvedSession,
    broker_session: Option<String>,
    running: bool,
    /// Cancellation handle of the running turn, if any.
    ///
    /// The broker admits a session asynchronously, so a `session/cancel` that arrives before
    /// [`ConnectionState::attach_broker_session`] has no broker id to address yet. The token exists
    /// from the moment the turn starts, so such a cancellation is still delivered instead of
    /// silently dropped, which would let the run continue to completion.
    cancel: Option<tokio_util::sync::CancellationToken>,
    /// Finished turns (request, result), oldest first, capped at `[acp] carry_turns`.
    history: std::collections::VecDeque<(String, String)>,
    /// Request text of the running turn, recorded into `history` when it finishes.
    pending_prompt: Option<String>,
}

/// Appends earlier turns before `prompt` so a follow-up has the conversation's context.
///
/// Each broker session starts from a fresh frozen prefix, so the history travels in the dynamic
/// task text and never disturbs the shared KV-cache prefix. Render order matters for that cache:
/// old turns come first, oldest to newest, and the new request sits at the very end. Turn N+1
/// therefore repeats turn N's history bytes verbatim, and the provider's prefix cache only has to
/// process the newly appended turn instead of re-reading the whole conversation.
///
/// The newest carried turn keeps `max_last_prompt_chars` because it is the request a cancel or a
/// steer interrupted: a long delegated task must still be readable in full by the next turn.
/// Older turns stay on the smaller `max_prompt_chars` budget so the prompt cannot grow without
/// bound; a turn demoted to an older slot is re-clipped there, which is the one place the
/// repeated bytes change.
fn with_history(
    history: &std::collections::VecDeque<(String, String)>,
    prompt: &str,
    max_prompt_chars: usize,
    max_last_prompt_chars: usize,
    max_result_chars: usize,
) -> String {
    if history.is_empty() {
        return prompt.to_string();
    }
    let clip = |text: &str, max: usize| {
        let mut clipped: String = text.trim().chars().take(max).collect();
        if text.trim().chars().count() > max {
            clipped.push_str(" …");
        }
        clipped
    };
    let newest = history.len() - 1;
    let mut out =
        String::from("Earlier turns of this conversation, oldest first, for context only:\n");
    for (index, (request, result)) in history.iter().enumerate() {
        let turn = index + 1;
        let prompt_budget = if index == newest {
            max_last_prompt_chars
        } else {
            max_prompt_chars
        };
        out.push_str(&format!(
            "\n[turn {turn} request]\n{}\n[turn {turn} result]\n{}\n",
            clip(request, prompt_budget.max(1)),
            clip(result, max_result_chars.max(1))
        ));
    }
    out.push_str("\n---\nCurrent request:\n");
    out.push_str(prompt);
    out
}

/// Characters of transcript excerpt quoted in one handoff digest line.
const HANDOFF_EXCERPT_CHARS: usize = 400;

/// Changed-file paths listed in one handoff digest; the total count is always reported.
const HANDOFF_CHANGED_FILE_LIMIT: usize = 12;

/// Label opening the broker summary line of a handoff digest.
const SUMMARY_LABEL: &str = "\nsummary: ";

/// Label opening the last-progress line of a handoff digest.
const PROGRESS_LABEL: &str = "\nlast progress: ";

/// Collapses `text` onto one line so a digest renders as a single deterministic paragraph.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Clips `text` to at most `max` characters, marking a cut with an ellipsis inside the budget.
fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    if max <= 1 {
        return "…".chars().take(max).collect();
    }
    let mut clipped: String = text.chars().take(max - 1).collect();
    clipped.push('…');
    clipped
}

/// Canonical wire name of a stop reason (`cancelled`, `max_steps`, ...).
fn stop_reason_label(reason: BrokerStopReason) -> String {
    serde_json::to_value(reason)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "failed".to_string())
}

/// Builds the bounded progress handoff recorded for a turn that ended without completing.
///
/// A cancelled, timed-out, stalled, failed, or step-limited turn used to be recorded as the bare
/// broker summary (`"session cancelled by broker"`), so the next turn of the same ACP session had
/// no idea what the interrupted one had already done and re-explored the workspace from scratch.
/// The digest keeps the stop reason, the steps consumed, where the work sits (branch, worktree,
/// changed files) and the last progress text observed. `budget` caps the whole digest in
/// characters, so the carried history stays bounded however long the interrupted run was.
pub fn handoff_digest(
    status: &SessionStatus,
    progress_tail: Option<&str>,
    budget: usize,
) -> String {
    let budget = budget.max(1);
    let reason = status.stop_reason.unwrap_or(BrokerStopReason::Failed);
    let mut out = format!(
        "[incomplete turn] stop_reason={}; steps {}/{}",
        stop_reason_label(reason),
        status.steps,
        status.max_steps,
    );
    if let Some(detail) = status.stop_detail.as_ref() {
        let cause = one_line(&detail.cause);
        let why = one_line(&detail.reason);
        if !cause.is_empty() || !why.is_empty() {
            out.push_str(&format!("; detail {cause}: {why}"));
        }
    }
    if let Some(branch) = status.branch_name.as_deref() {
        out.push_str(&format!("\nbranch: {branch}"));
    }
    if let Some(worktree) = status.worktree_path.as_ref() {
        out.push_str(&format!("\nworktree: {}", worktree.display()));
    }
    if !status.changed_files.is_empty() {
        let names: Vec<&str> = status
            .changed_files
            .iter()
            .take(HANDOFF_CHANGED_FILE_LIMIT)
            .map(|file| file.path.as_str())
            .collect();
        let omitted = status.changed_files.len().saturating_sub(names.len());
        let suffix = if omitted > 0 {
            format!(" (+{omitted} more)")
        } else {
            String::new()
        };
        out.push_str(&format!(
            "\nchanged files ({}): {}{suffix}",
            status.changed_files.len(),
            names.join(", ")
        ));
    }
    // The status lines are capped first so a pathological path list cannot crowd out the rest.
    out = clip_chars(&out, budget);
    let remaining = budget.saturating_sub(out.chars().count());
    let summary = status
        .summary
        .as_deref()
        .map(one_line)
        .filter(|summary| !summary.is_empty());
    let progress = progress_tail.map(one_line).filter(|text| !text.is_empty());
    // Each side gets what it needs; when both want more than is left they split it evenly, so a
    // long broker report (a step-limited turn's findings) and the closing progress line both
    // survive inside the same budget.
    let wanted_summary = summary.as_ref().map_or(0, |text| {
        text.chars().count() + SUMMARY_LABEL.chars().count()
    });
    let wanted_progress = progress.as_ref().map_or(0, |text| {
        text.chars().count() + PROGRESS_LABEL.chars().count()
    });
    let (summary_budget, progress_budget) = if wanted_summary + wanted_progress <= remaining {
        (wanted_summary, wanted_progress)
    } else if wanted_summary == 0 {
        (0, remaining)
    } else if wanted_progress == 0 {
        (remaining, 0)
    } else {
        (remaining / 2, remaining - remaining / 2)
    };
    for (label, text, room) in [
        (SUMMARY_LABEL, summary, summary_budget),
        (PROGRESS_LABEL, progress, progress_budget),
    ] {
        let Some(text) = text else {
            continue;
        };
        let Some(room) = room.checked_sub(label.chars().count()) else {
            continue;
        };
        if room > 1 {
            out.push_str(label);
            out.push_str(&clip_chars(&text, room));
        }
    }
    out
}

/// Summarises where an interrupted run stopped from its transcript entries.
///
/// The last assistant text comes first because it is the model's own account of the work; the
/// last tool call follows so a run cancelled mid-command still says what it was doing. Returns
/// `None` when the transcript holds nothing usable — transcripts can be disabled or pruned —
/// which lets the caller fall back to the broker status fields alone.
pub fn transcript_progress_tail(entries: &[TranscriptEntry]) -> Option<String> {
    let last = |role: TranscriptRole| {
        entries
            .iter()
            .rev()
            .find(|entry| entry.role == role && !entry.content.trim().is_empty())
    };
    let mut parts = Vec::new();
    if let Some(assistant) = last(TranscriptRole::Assistant) {
        let text = one_line(&assistant.content);
        parts.push(format!(
            "last assistant text: {}",
            clip_chars(&text, HANDOFF_EXCERPT_CHARS)
        ));
    }
    if let Some(tool) = last(TranscriptRole::Tool) {
        let name = tool.tool_name.as_deref().unwrap_or("tool");
        let text = one_line(&tool.content);
        parts.push(format!(
            "last tool {name}: {}",
            clip_chars(&text, HANDOFF_EXCERPT_CHARS)
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" | "))
}

/// Schema version of a persisted ACP session record.
const STORED_SESSION_SCHEMA_VERSION: u32 = 1;

/// Subdirectory of `data_dir` holding the resumable ACP sessions.
const SESSION_STATE_DIR: &str = "acp-sessions";

/// Longest session id accepted from a client; longer ids never reach the filesystem.
const MAX_SESSION_ID_CHARS: usize = 64;

/// Ceiling for one persisted session record. The carried history is bounded far below this by
/// `[acp] carry_turns` and the carry budgets, so a bigger file is corrupt or foreign and refused
/// rather than parsed.
const MAX_SESSION_STATE_BYTES: u64 = 1024 * 1024;

/// One carried turn of a persisted ACP session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredTurn {
    /// Request text the turn was asked with, clipped to the carry prompt budget.
    request: String,
    /// Result (or handoff digest) recorded for the turn, clipped to the carry result budget.
    result: String,
}

/// ACP session state persisted under `data_dir` so `session/load` can resume it.
///
/// It holds exactly what a resumed session needs — the request the session was created from, the
/// settings changed through `session/set_config_option`, and the carried history — and nothing
/// about the connection that wrote it, so a new connection can pick the session up unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredSession {
    /// Schema version of this record.
    schema_version: u32,
    /// The ACP session id this record belongs to; a mismatch is refused on load.
    session_id: String,
    /// Working directory the session was created for.
    cwd: PathBuf,
    /// Parsed `_meta.workbee` options, re-validated against the current configuration on load.
    options: SessionOptions,
    /// Number of MCP servers the client offered (reported only).
    mcp_servers: usize,
    /// Per-session system instructions supplied through ACP.
    system_prompt_append: Option<String>,
    /// Validated additional read-only roots.
    additional_directories: Vec<PathBuf>,
    /// Values changed through `session/set_config_option`.
    settings: SessionSettings,
    /// Carried turns, oldest first.
    history: Vec<StoredTurn>,
}

impl StoredSession {
    /// Captures the resumable state of `entry` under `session_id`.
    ///
    /// The history is clipped with the same budgets `with_history` replays it with, so a record
    /// can never grow past `[acp] carry_turns` turns of bounded text.
    fn capture(session_id: &str, entry: &SessionEntry, config: &WorkbeeConfig) -> Self {
        let prompt_budget = config
            .acp
            .carry_prompt_chars
            .max(config.acp.carry_last_prompt_chars)
            .max(1);
        let result_budget = config.acp.carry_result_chars.max(1);
        Self {
            schema_version: STORED_SESSION_SCHEMA_VERSION,
            session_id: session_id.to_string(),
            cwd: entry.request.cwd.clone(),
            options: entry.request.options.clone(),
            mcp_servers: entry.request.mcp_servers,
            system_prompt_append: entry.request.system_prompt_append.clone(),
            additional_directories: entry.request.additional_directories.clone(),
            settings: entry.settings,
            history: entry
                .history
                .iter()
                .map(|(request, result)| StoredTurn {
                    request: clip_chars(request, prompt_budget),
                    result: clip_chars(result, result_budget),
                })
                .collect(),
        }
    }

    /// Rebuilds the raw session request this record was created from.
    fn request(&self) -> SessionRequest {
        SessionRequest {
            cwd: self.cwd.clone(),
            options: self.options.clone(),
            mcp_servers: self.mcp_servers,
            system_prompt_append: self.system_prompt_append.clone(),
            additional_directories: self.additional_directories.clone(),
        }
    }
}

/// Whether `session_id` may be mapped to a file name.
///
/// Ids arrive from the client and reach the filesystem, so anything outside `[A-Za-z0-9_-]` is
/// refused before a path is built: `session/load` can never address a file outside the session
/// directory.
fn is_addressable_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.chars().count() <= MAX_SESSION_ID_CHARS
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Shared state for one ACP connection: configuration, broker link, and session registry.
///
/// Every method is synchronous except the broker helpers, and no lock is ever held across an
/// await, so the dispatch loop can serve `session/cancel` while a prompt is streaming.
#[derive(Debug)]
pub struct ConnectionState {
    config: WorkbeeConfig,
    launcher: BrokerLauncher,
    defaults: AcpDefaults,
    sessions: Mutex<BTreeMap<String, SessionEntry>>,
    subagents: AtomicBool,
    closed: AtomicBool,
    /// `clientInfo` (name, version) from `initialize`, reported as the caller of every bee.
    client_info: Mutex<Option<(String, String)>>,
}

impl ConnectionState {
    /// Builds a connection state over `config` and `launcher` with fail-closed launch defaults.
    pub fn new(config: WorkbeeConfig, launcher: BrokerLauncher) -> Self {
        Self::with_defaults(config, launcher, AcpDefaults::default())
    }

    /// Builds a connection state with explicit launch defaults (`--default-profile` and friends).
    pub fn with_defaults(
        config: WorkbeeConfig,
        launcher: BrokerLauncher,
        defaults: AcpDefaults,
    ) -> Self {
        Self {
            config,
            launcher,
            defaults,
            sessions: Mutex::new(BTreeMap::new()),
            subagents: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            client_info: Mutex::new(None),
        }
    }

    /// Returns the configuration this connection enforces.
    pub fn config(&self) -> &WorkbeeConfig {
        &self.config
    }

    /// Returns the broker launcher this connection uses.
    pub fn launcher(&self) -> &BrokerLauncher {
        &self.launcher
    }

    /// Returns the launch defaults every session of this connection is bounded by.
    pub fn defaults(&self) -> &AcpDefaults {
        &self.defaults
    }

    /// Returns whether any LLM endpoint is configured at all.
    pub fn llm_configured(&self) -> bool {
        self.config.llm.is_enabled()
    }

    /// Returns whether `profile` resolves to a concrete LLM endpoint.
    ///
    /// A profile-only override (for example only `[llm.profiles.scout]` set) leaves the other
    /// profiles without an endpoint even though the configuration is enabled overall, so the
    /// session gate checks the resolved profile instead of the global flag.
    pub fn llm_configured_for(&self, profile: PolicyProfile) -> bool {
        self.config.llm.resolve(profile, None).is_some()
    }

    /// Validates a `session/new` request and returns its resolved settings.
    pub fn resolve(
        &self,
        request: &SessionRequest,
        settings: SessionSettings,
    ) -> Result<ResolvedSession, AcpError> {
        let mut resolved = resolve_session(
            &request.cwd,
            &request.options,
            settings,
            request.mcp_servers,
            &self.config,
            &self.defaults,
        )?;
        resolved.system_prompt_append = request.system_prompt_append.clone();
        resolved.additional_directories = request.additional_directories.clone();
        Ok(resolved)
    }

    /// Records whether the client advertised `clientCapabilities.subagents`.
    pub fn set_subagent_capability(&self, capable: bool) {
        self.subagents.store(capable, Ordering::SeqCst);
    }

    /// Records the client's `initialize.clientInfo`.
    pub fn set_client_info(&self, name: String, version: String) {
        *self
            .client_info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((name, version));
    }

    fn caller(&self) -> workbee_broker::protocol::CallerInfo {
        let info = self
            .client_info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        workbee_broker::local_caller(
            workbee_broker::protocol::CallerKind::Acp,
            info.as_ref().map(|(name, _)| name.clone()),
            info.map(|(_, version)| version),
            None,
        )
    }

    /// Records the finished turn's result so later turns can replay it (`[acp] carry_turns`).
    ///
    /// The record is persisted straight away, so a `session/load` on a later connection replays
    /// this turn even though the process that ran it is gone.
    pub fn record_turn(&self, session_id: &str, result: &str) {
        let carry = self.config.acp.carry_turns;
        let mut sessions = self.sessions();
        let Some(entry) = sessions.get_mut(session_id) else {
            return;
        };
        let Some(prompt) = entry.pending_prompt.take() else {
            return;
        };
        if carry == 0 {
            return;
        }
        entry.history.push_back((prompt, result.to_string()));
        while entry.history.len() > carry {
            entry.history.pop_front();
        }
        self.persist_session(session_id, entry);
    }

    /// Returns whether `session/update` may carry `subagent_update` entries.
    pub fn subagents_enabled(&self) -> bool {
        self.subagents.load(Ordering::SeqCst)
    }

    /// Marks this connection closed; further prompts are refused.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// Returns whether the connection already reached its close callback.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Validates and registers a session; returns its ACP session id and resolved settings.
    pub fn open_session(
        &self,
        request: SessionRequest,
    ) -> Result<(String, ResolvedSession), AcpError> {
        if self.is_closed() {
            return Err(AcpError::Closed);
        }
        let settings = SessionSettings::default();
        let resolved = self.resolve(&request, settings)?;
        // Without an LLM endpoint no bee can run: refuse the session with `auth_required`
        // (`-32000`) naming the terminal-auth setup instead of admitting a session that can
        // only fail later inside the broker. Option validation above still runs first.
        if !self.llm_configured_for(resolved.profile) {
            return Err(AcpError::AuthRequired(auth_required_message()));
        }
        // Ids are unique across connections, not per connection: a client resumes a session on a
        // fresh runtime by quoting the id it was given, so a reused `acp-1` would resume an
        // unrelated conversation.
        let session_id = format!("acp-{}", ulid::Ulid::generate());
        let mut sessions = self.sessions();
        sessions.insert(
            session_id.clone(),
            SessionEntry {
                request,
                settings,
                resolved: resolved.clone(),
                broker_session: None,
                running: false,
                cancel: None,
                history: std::collections::VecDeque::new(),
                pending_prompt: None,
            },
        );
        if let Some(entry) = sessions.get(&session_id) {
            self.persist_session(&session_id, entry);
        }
        Ok((session_id, resolved))
    }

    /// Restores a persisted session for `session/load` and returns its re-validated settings.
    ///
    /// The stored record is authoritative for the session's request and settings, so a client
    /// cannot widen a session by loading it again. The working directory it names is checked
    /// against the one the session was created for, and everything is re-validated through
    /// [`Self::resolve`] against the *current* configuration: a session never resumes into wider
    /// rights than this connection allows, and a missing LLM endpoint still answers
    /// `auth_required`. An unknown id, a corrupt or newer-schema record, and a cwd mismatch all
    /// fail closed with an explicit error instead of quietly starting an empty session.
    pub fn load_session(&self, session_id: &str, cwd: &Path) -> Result<ResolvedSession, AcpError> {
        if self.is_closed() {
            return Err(AcpError::Closed);
        }
        if !is_addressable_session_id(session_id) {
            return Err(AcpError::UnknownSession(session_id.to_string()));
        }
        if let Some(entry) = self.sessions().get(session_id) {
            return Ok(entry.resolved.clone());
        }
        let record = self.read_session_state(session_id)?;
        let requested = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let stored = std::fs::canonicalize(&record.cwd).unwrap_or_else(|_| record.cwd.clone());
        if stored != requested {
            return Err(AcpError::Options(format!(
                "session {session_id} was created for cwd '{}' and cannot be loaded for '{}'",
                stored.display(),
                requested.display()
            )));
        }
        let request = record.request();
        let settings = record.settings;
        let resolved = self.resolve(&request, settings)?;
        if !self.llm_configured_for(resolved.profile) {
            return Err(AcpError::AuthRequired(auth_required_message()));
        }
        let mut history: std::collections::VecDeque<(String, String)> = record
            .history
            .into_iter()
            .map(|turn| (turn.request, turn.result))
            .collect();
        // The record was written under whatever `carry_turns` was in force then; a smaller budget
        // now applies immediately instead of only from the next recorded turn on.
        while history.len() > self.config.acp.carry_turns {
            history.pop_front();
        }
        self.sessions().insert(
            session_id.to_string(),
            SessionEntry {
                request,
                settings,
                resolved: resolved.clone(),
                broker_session: None,
                running: false,
                cancel: None,
                history,
                pending_prompt: None,
            },
        );
        Ok(resolved)
    }

    /// Reads and validates the persisted record of `session_id`.
    fn read_session_state(&self, session_id: &str) -> Result<StoredSession, AcpError> {
        let Some(path) = self.session_state_path(session_id)? else {
            return Err(AcpError::UnknownSession(session_id.to_string()));
        };
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(AcpError::UnknownSession(session_id.to_string()));
            }
            Err(err) => return Err(AcpError::Io(err)),
        };
        if metadata.len() > MAX_SESSION_STATE_BYTES {
            return Err(AcpError::UnreadableSession(
                session_id.to_string(),
                format!(
                    "the record is {} bytes, above the {MAX_SESSION_STATE_BYTES}-byte ceiling",
                    metadata.len()
                ),
            ));
        }
        let raw = std::fs::read(&path)?;
        let record: StoredSession = serde_json::from_slice(&raw)
            .map_err(|err| AcpError::UnreadableSession(session_id.to_string(), err.to_string()))?;
        if record.schema_version != STORED_SESSION_SCHEMA_VERSION {
            return Err(AcpError::UnreadableSession(
                session_id.to_string(),
                format!(
                    "schema version {} is not supported (expected {STORED_SESSION_SCHEMA_VERSION})",
                    record.schema_version
                ),
            ));
        }
        if record.session_id != session_id {
            return Err(AcpError::UnreadableSession(
                session_id.to_string(),
                format!("the record belongs to session '{}'", record.session_id),
            ));
        }
        Ok(record)
    }

    /// Persists the resumable state of `session_id`, replacing the previous record atomically.
    ///
    /// A persistence failure is logged and never fails the turn: resuming is an optimisation and
    /// the live session keeps working either way.
    fn persist_session(&self, session_id: &str, entry: &SessionEntry) {
        if let Err(err) = self.write_session_state(session_id, entry) {
            tracing::warn!(%session_id, error = %err, "ACP session state was not persisted");
        }
    }

    /// Writes one session record through a temporary file renamed over the previous record, so a
    /// crash mid-write leaves the last good record in place instead of a truncated one.
    fn write_session_state(&self, session_id: &str, entry: &SessionEntry) -> Result<(), AcpError> {
        let Some(path) = self.session_state_path(session_id)? else {
            return Ok(());
        };
        let Some(dir) = path.parent() else {
            return Ok(());
        };
        std::fs::create_dir_all(dir)?;
        let record = StoredSession::capture(session_id, entry, &self.config);
        let mut temp = path.clone().into_os_string();
        temp.push(".tmp");
        let temp = PathBuf::from(temp);
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(&serde_json::to_vec(&record)?)?;
        file.sync_all()?;
        std::fs::rename(&temp, &path)?;
        Ok(())
    }

    /// Returns the directory holding persisted ACP session state under `data_dir`.
    fn session_state_dir(&self) -> Result<PathBuf, AcpError> {
        Ok(self
            .config
            .resolve_storage_layout()?
            .data_dir()
            .join(SESSION_STATE_DIR))
    }

    /// Returns the record path of `session_id`, or `None` when the id is not addressable.
    fn session_state_path(&self, session_id: &str) -> Result<Option<PathBuf>, AcpError> {
        if !is_addressable_session_id(session_id) {
            return Ok(None);
        }
        Ok(Some(
            self.session_state_dir()?.join(format!("{session_id}.json")),
        ))
    }
    /// Applies a `session/set_config_option` change and returns the re-resolved session.
    ///
    /// The change is validated exactly like `session/new` (profile ceiling, `--scope-to-cwd`,
    /// clamping); a rejected change leaves the session untouched. A running turn keeps the
    /// settings it was admitted with, so changes are refused until it settles.
    pub fn set_config(
        &self,
        session_id: &str,
        change: ConfigChange,
    ) -> Result<ResolvedSession, AcpError> {
        if self.is_closed() {
            return Err(AcpError::Closed);
        }
        let mut sessions = self.sessions();
        let entry = sessions
            .get_mut(session_id)
            .ok_or_else(|| AcpError::UnknownSession(session_id.to_string()))?;
        if entry.running {
            return Err(AcpError::PromptInProgress(session_id.to_string()));
        }
        let mut settings = entry.settings;
        match change {
            ConfigChange::ReadOnly(read_only) => {
                settings.read_only = Some(read_only);
                settings.profile = None;
            }
            ConfigChange::Profile(profile) => {
                settings.read_only = Some(profile.is_read_only());
                settings.profile = Some(profile);
            }
            ConfigChange::Budget(budget) => settings.budget = budget,
            ConfigChange::AllowPublishPr(allow) => settings.allow_publish_pr = Some(allow),
        }
        let resolved = self.resolve(&entry.request, settings)?;
        entry.settings = settings;
        entry.resolved = resolved.clone();
        self.persist_session(session_id, entry);
        Ok(resolved)
    }

    /// Marks a prompt as running and returns the turn's settings plus the broker task.
    ///
    /// A leading `<!-- workbee: {...} -->` directive is stripped from `prompt` before it reaches
    /// the broker. Its tracking fields persist on the session; its `skills` and `scopePaths` only
    /// shape this turn and can only narrow what the session already allows.
    pub fn begin_prompt(
        &self,
        session_id: &str,
        prompt: String,
    ) -> Result<(ResolvedSession, SpawnTask), AcpError> {
        self.begin_prompt_with_images(session_id, prompt, Vec::new())
    }

    /// Same as [`Self::begin_prompt`], with inline images admitted from this ACP turn.
    pub fn begin_prompt_with_images(
        &self,
        session_id: &str,
        prompt: String,
        images: Vec<workbee_broker::protocol::ImageRef>,
    ) -> Result<(ResolvedSession, SpawnTask), AcpError> {
        if self.is_closed() {
            return Err(AcpError::Closed);
        }
        let parsed = parse_prompt(&prompt);
        for warning in &parsed.warnings {
            tracing::warn!(%session_id, %warning, "prompt directive kept as plain text");
        }
        if parsed.text.trim().is_empty() {
            return Err(AcpError::Options(
                "prompt must contain text besides the workbee directive".to_string(),
            ));
        }
        let mut sessions = self.sessions();
        let entry = sessions
            .get_mut(session_id)
            .ok_or_else(|| AcpError::UnknownSession(session_id.to_string()))?;
        if entry.running {
            return Err(AcpError::PromptInProgress(session_id.to_string()));
        }
        let mut turn = match parsed.directive {
            Some(directive) => self.apply_directive(entry, directive),
            None => entry.resolved.clone(),
        };
        // Enforce non-git editor restriction at prompt time (not `session/new`) so clients can
        // open a session in a non-git directory and switch to `scout`/`verifier` first.
        if turn.profile == PolicyProfile::Editor
            && !self.config.permissions.allow_non_git_editor
            && workbee_broker::worktree::git_toplevel(&turn.cwd)
                .ok()
                .flatten()
                .is_none()
        {
            return Err(AcpError::Options(format!(
                "editor profile requires a git repository when [permissions].allow_non_git_editor \
                 is false, but cwd '{}' is not inside a git work tree",
                turn.cwd.display()
            )));
        }
        // A directive that stayed plain text is reported too, so a client sees why nothing applied.
        turn.ignored_directives.extend(
            parsed
                .warnings
                .iter()
                .map(|warning| format!("directive: {warning}")),
        );
        for ignored in &turn.ignored_directives {
            tracing::warn!(%session_id, directive = %ignored, "prompt directive field ignored");
        }
        entry.running = true;
        // A previous turn's broker session is settled; keeping it would let a `session/cancel`
        // address the finished run instead of this one.
        entry.broker_session = None;
        entry.cancel = Some(tokio_util::sync::CancellationToken::new());
        let prompt = with_history(
            &entry.history,
            &parsed.text,
            self.config.acp.carry_prompt_chars,
            self.config.acp.carry_last_prompt_chars,
            self.config.acp.carry_result_chars,
        );
        entry.pending_prompt = Some(parsed.text);
        drop(sessions);
        let mut task = turn.spawn_task(prompt);
        task.caller = Some(self.caller());
        task.images = images;
        // Ask the user before an `editor` ACP bee pushes ([acp] confirm_publish_pr). The broker
        // strips this mark for every other caller kind, so it can never widen the publish
        // ceiling or make an MCP `bee_spawn` bee popup.
        if self.defaults.confirm_publish_pr() && turn.profile == workbee_core::PolicyProfile::Editor
        {
            task.tags.insert(
                workbee_broker::agent::confirmations::CONFIRM_PUBLISH_PR_TAG.to_string(),
                "1".to_string(),
            );
        }
        Ok((turn, task))
    }

    /// Applies a parsed directive: tracking fields persist on the session, the rest is per turn.
    fn apply_directive(
        &self,
        entry: &mut SessionEntry,
        directive: PromptDirective,
    ) -> ResolvedSession {
        let mut ignored = directive.ignored;

        let has_tracking = !directive.tags.is_empty()
            || directive.work_id.is_some()
            || directive.project_id.is_some();
        if has_tracking {
            let mut request = entry.request.clone();
            request.options.tags.extend(directive.tags);
            if let Some(work_id) = directive.work_id {
                request.options.work_id = Some(work_id);
            }
            if let Some(project_id) = directive.project_id {
                request.options.project_id = Some(project_id);
            }
            match self.resolve(&request, entry.settings) {
                Ok(resolved) => {
                    entry.request = request;
                    entry.resolved = resolved;
                }
                Err(err) => ignored.push(format!("tags: {err}")),
            }
        }

        let mut turn = entry.resolved.clone();
        if let Some(branch) = directive.branch_name {
            match workbee_core::validate_branch_name(&branch) {
                Ok(()) => turn.branch_name = Some(branch),
                Err(reason) => ignored.push(format!("branchName: {reason}")),
            }
        }
        if !directive.skills.is_empty() {
            let mut skills = turn.skills.clone();
            for skill in directive.skills {
                if !skills.contains(&skill) {
                    skills.push(skill);
                }
            }
            match validate_skills(&skills, self.config.rules.max_explicit_skills) {
                Ok(()) => turn.skills = skills,
                Err(err) => ignored.push(format!("skills: {err}")),
            }
        }
        if let Some(requested) = directive.scope_paths {
            match narrow_scope(&turn.scope_paths, &requested) {
                Ok(narrowed) => turn.scope_paths = narrowed,
                Err(reason) => ignored.push(format!("scopePaths: {reason}")),
            }
        }
        // Publishing rights only narrow: a directive may turn the session's resolved
        // permission off for this turn, never on — the session resolution (config option,
        // `_meta.workbee`, ACP default, `[permissions] allow_publish_pr` ceiling) stands.
        match directive.allow_publish_pr {
            Some(false) => turn.allow_publish_pr = false,
            Some(true) if !turn.allow_publish_pr => {
                ignored.push(
                    "allowPublishPr: a prompt directive cannot widen the session permission"
                        .to_string(),
                );
            }
            Some(true) | None => {}
        }
        turn.ignored_directives = ignored;
        turn
    }

    /// Returns the cancellation token of the turn currently running for `session_id`.
    ///
    /// Present from the moment the turn starts, so a cancel that arrives before the broker session
    /// id is known still reaches the turn.
    pub fn cancel_token(&self, session_id: &str) -> Option<tokio_util::sync::CancellationToken> {
        self.sessions()
            .get(session_id)
            .and_then(|entry| entry.cancel.clone())
    }

    /// Requests cancellation of the turn running for `session_id`, if any.
    ///
    /// Returns the broker session id when one is already attached so the caller can cancel it over
    /// IPC; when the turn has not been admitted yet the token is still raised and the turn cancels
    /// as soon as it learns its broker id.
    pub fn request_cancel(&self, session_id: &str) -> Option<String> {
        let mut sessions = self.sessions();
        let entry = sessions.get_mut(session_id)?;
        if let Some(cancel) = entry.cancel.as_ref() {
            cancel.cancel();
        }
        entry.broker_session.clone()
    }

    /// Associates the running ACP session with the broker session that serves it.
    pub fn attach_broker_session(
        &self,
        session_id: &str,
        broker_session: &str,
    ) -> Result<(), AcpError> {
        let mut sessions = self.sessions();
        let entry = sessions
            .get_mut(session_id)
            .ok_or_else(|| AcpError::UnknownSession(session_id.to_string()))?;
        entry.broker_session = Some(broker_session.to_string());
        Ok(())
    }

    /// Clears the running flag once a prompt turn settled.
    pub fn finish_prompt(&self, session_id: &str) {
        let mut sessions = self.sessions();
        if let Some(entry) = sessions.get_mut(session_id) {
            entry.running = false;
            entry.cancel = None;
        }
    }

    /// Returns every broker session that is still attached to this connection.
    pub fn live_broker_sessions(&self) -> Vec<String> {
        self.sessions()
            .values()
            .filter_map(|entry| entry.broker_session.clone())
            .collect()
    }

    /// Opens an IPC connection, starting the daemon when none is listening.
    pub async fn connect_or_spawn(&self) -> Result<BrokerClient, AcpError> {
        Ok(self.launcher.connect_or_spawn().await?)
    }

    /// Opens an IPC connection to an already running daemon.
    ///
    /// Cancellation never starts a broker: a shim that is shutting down must not spawn work.
    pub async fn connect(&self) -> Result<BrokerClient, AcpError> {
        Ok(BrokerClient::connect(self.launcher.runtime()).await?)
    }

    /// Starts the daemon when it is not already listening and returns whether one was needed.
    pub async fn ensure_broker(&self) -> Result<bool, AcpError> {
        if BrokerClient::connect(self.launcher.runtime()).await.is_ok() {
            return Ok(false);
        }
        self.launcher.connect_or_spawn().await?;
        Ok(true)
    }

    /// Cancels one broker session without removing its worktree.
    pub async fn cancel_broker_session(
        &self,
        broker_session: &str,
    ) -> Result<Vec<String>, AcpError> {
        let client = match self.connect().await {
            Ok(client) => client,
            Err(AcpError::Broker(BrokerError::NotRunning)) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let result = client
            .cancel_session(CancelSessionParams {
                session_ids: vec![broker_session.to_string()],
                batch_ids: Vec::new(),
                cleanup_worktrees: false,
            })
            .await?;
        Ok(result
            .cancellations
            .into_iter()
            .filter(|outcome| outcome.cancelled)
            .map(|outcome| outcome.session_id)
            .collect())
    }

    /// Cancels every broker session still attached to this connection.
    ///
    /// Used by the close callback and by the stdio shim's signal handler so a vanished client
    /// never leaves a running agent loop consuming tokens.
    pub async fn cancel_all(&self) -> Result<Vec<String>, AcpError> {
        let sessions = self.live_broker_sessions();
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let client = match self.connect().await {
            Ok(client) => client,
            Err(AcpError::Broker(BrokerError::NotRunning)) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let result = client
            .cancel_session(CancelSessionParams {
                session_ids: sessions,
                batch_ids: Vec::new(),
                cleanup_worktrees: false,
            })
            .await?;
        Ok(result
            .cancellations
            .into_iter()
            .filter(|outcome| outcome.cancelled)
            .map(|outcome| outcome.session_id)
            .collect())
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, SessionEntry>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::{TempDir, tempdir_in};

    /// Short-path tempdir for Unix-socket-length-sensitive tests: prefers `/tmp` (keeps UDS
    /// paths under the limit outside the sandbox), falls back to the default temp dir when
    /// `/tmp` is not writable (inside a sandbox).
    fn short_tempdir() -> std::io::Result<TempDir> {
        match tempdir_in("/tmp") {
            Ok(dir) => Ok(dir),
            Err(_) => tempfile::tempdir(),
        }
    }
    use workbee_broker::RuntimePaths;
    use workbee_core::PolicyProfile;

    use super::*;

    /// Returns the state plus the temp directory that keeps its runtime path valid.
    ///
    /// The configuration carries a (never contacted) LLM endpoint: the scripted runner
    /// replaces the real one, but `session/new` still refuses to open a session for a profile
    /// with no endpoint, exactly as a production connection would.
    fn state() -> (ConnectionState, TempDir) {
        let tmp = short_tempdir().expect("short /tmp dir for the UDS path");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        let mut config = WorkbeeConfig::default();
        config.llm.base_url = Some("http://127.0.0.1:4000/v1".to_string());
        // A temp data_dir keeps the persisted session records out of the real one.
        config.storage.data_dir = Some(tmp.path().join("data"));
        (
            ConnectionState::new(config, BrokerLauncher::new(runtime)),
            tmp,
        )
    }

    fn request() -> SessionRequest {
        SessionRequest {
            cwd: PathBuf::from("/tmp"),
            options: SessionOptions {
                max_steps: Some(4),
                ..SessionOptions::default()
            },
            mcp_servers: 0,
            system_prompt_append: None,
            additional_directories: Vec::new(),
        }
    }

    #[test]
    fn prompt_requires_the_session_and_runs_once_at_a_time() {
        let (state, _tmp) = state();
        assert!(matches!(
            state.begin_prompt("missing", "hi".to_string()),
            Err(AcpError::UnknownSession(_))
        ));

        let (session, _) = state.open_session(request()).expect("open session");
        let (_, task) = state
            .begin_prompt(&session, "hi".to_string())
            .expect("begin");
        assert_eq!(task.max_steps, Some(4));
        assert!(matches!(
            state.begin_prompt(&session, "again".to_string()),
            Err(AcpError::PromptInProgress(_))
        ));

        state.finish_prompt(&session);
        state
            .begin_prompt(&session, "again".to_string())
            .expect("begin again");
    }

    #[test]
    fn closing_the_connection_refuses_new_work() {
        let (state, _tmp) = state();
        state.close();
        assert!(matches!(
            state.open_session(request()),
            Err(AcpError::Closed)
        ));
    }

    #[test]
    fn session_new_without_an_llm_endpoint_is_auth_required() {
        let tmp = short_tempdir().expect("short /tmp dir for the UDS path");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        let unconfigured = ConnectionState::new(
            WorkbeeConfig::default(),
            BrokerLauncher::new(runtime.clone()),
        );
        assert!(!unconfigured.llm_configured());
        let err = unconfigured
            .open_session(request())
            .expect_err("no endpoint anywhere must refuse the session");
        assert!(
            matches!(err, AcpError::AuthRequired(ref message) if message.contains("workbee init")),
            "expected AuthRequired naming the setup, got {err:?}"
        );

        // An endpoint for another profile only does not unlock this session's profile.
        let mut scout_only = WorkbeeConfig::default();
        scout_only.llm.profiles.scout = Some(workbee_core::LlmEndpointOverride {
            base_url: Some("http://127.0.0.1:4000/v1".to_string()),
            ..workbee_core::LlmEndpointOverride::default()
        });
        scout_only.storage.data_dir = Some(tmp.path().join("data"));
        let scout_only = ConnectionState::new(scout_only, BrokerLauncher::new(runtime));
        assert!(scout_only.llm_configured());
        // The per-profile endpoint serves the read-only default session but never a read-write
        // one, so an editor session still fails closed.
        assert!(scout_only.llm_configured_for(PolicyProfile::Scout));
        assert!(!scout_only.llm_configured_for(PolicyProfile::Editor));
        let read_write = SessionRequest {
            options: SessionOptions {
                read_only: Some(false),
                ..SessionOptions::default()
            },
            ..request()
        };
        assert!(matches!(
            scout_only.open_session(read_write),
            Err(AcpError::AuthRequired(_))
        ));
    }

    #[tokio::test]
    async fn cancelling_without_a_broker_is_a_no_op() {
        let (state, _tmp) = state();
        assert_eq!(
            state.cancel_all().await.expect("no broker"),
            Vec::<String>::new()
        );
        state
            .cancel_broker_session("sess_missing")
            .await
            .expect("no broker");
    }

    fn editor_like_request(scope: &[&str]) -> SessionRequest {
        // Read-write on /tmp (not a git checkout) exercises narrowing without a repository.
        SessionRequest {
            cwd: PathBuf::from("/tmp"),
            options: SessionOptions {
                read_only: Some(false),
                scope_paths: scope.iter().map(|item| (*item).to_string()).collect(),
                skills: vec!["base".to_string()],
                ..SessionOptions::default()
            },
            mcp_servers: 0,
            system_prompt_append: None,
            additional_directories: Vec::new(),
        }
    }

    #[test]
    fn directives_strip_the_marker_persist_tracking_and_scope_per_turn_settings() {
        let (state, _tmp) = state();
        let (session, _) = state
            .open_session(editor_like_request(&["src/**"]))
            .expect("open");

        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"tags\":{\"workId\":\"SW-42\",\"team\":\"core\"},\
                 \"scopePaths\":[\"src/auth\"],\"skills\":[\"rust-idioms\"],\
                 \"profile\":\"editor\",\"maxSteps\":999} -->\nFix login."
                    .to_string(),
            )
            .expect("begin");
        assert_eq!(task.prompt, "Fix login.");
        assert_eq!(task.profile, Some(PolicyProfile::Editor));
        assert_eq!(task.work_id.as_deref(), Some("SW-42"));
        assert_eq!(task.tags.get("team").map(String::as_str), Some("core"));
        assert_eq!(
            task.scope_paths,
            ["src/auth".to_string(), "src/auth/**".to_string()]
        );
        assert_eq!(task.skills, ["base".to_string(), "rust-idioms".to_string()]);
        assert_eq!(
            task.max_steps,
            Some(WorkbeeConfig::default().limits.default_max_steps)
        );
        let mut ignored: Vec<&str> = turn
            .ignored_directives
            .iter()
            .map(|entry| entry.split(':').next().unwrap_or_default())
            .collect();
        ignored.sort_unstable();
        assert_eq!(ignored, ["maxSteps", "profile"]);
        state.finish_prompt(&session);

        // A later turn without a directive keeps tracking data but not the per-turn narrowing.
        let (turn, task) = state
            .begin_prompt(&session, "Next step.".to_string())
            .expect("begin again");
        assert_eq!(task.work_id.as_deref(), Some("SW-42"));
        assert_eq!(task.tags.get("team").map(String::as_str), Some("core"));
        assert_eq!(task.scope_paths, ["src/**".to_string()]);
        assert_eq!(task.skills, ["base".to_string()]);
        assert!(turn.ignored_directives.is_empty());
    }

    #[test]
    fn directives_cannot_widen_scope_or_exceed_the_skill_ceiling() {
        let (state, _tmp) = state();
        let (session, _) = state
            .open_session(editor_like_request(&["src/**"]))
            .expect("open");
        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"scopePaths\":[\"../etc\"],\"skills\":[\"a\",\"b\",\"c\",\"d\",\"e\",\"f\",\"g\",\"h\"]} --> go"
                    .to_string(),
            )
            .expect("begin");
        assert_eq!(task.scope_paths, ["src/**".to_string()]);
        assert_eq!(task.skills, ["base".to_string()]);
        let fields: Vec<&str> = turn
            .ignored_directives
            .iter()
            .map(|entry| entry.split(':').next().unwrap_or_default())
            .collect();
        assert_eq!(fields, ["skills", "scopePaths"]);
        state.finish_prompt(&session);

        // Invalid tags are ignored instead of failing the turn, and earlier tags survive.
        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"tags\":{\"bad key\":\"x\"}} --> go".to_string(),
            )
            .expect("begin");
        assert!(task.tags.is_empty());
        assert!(turn.ignored_directives[0].starts_with("tags:"));
    }

    #[test]
    fn branch_directives_apply_only_when_valid_and_unprotected() {
        let (state, _tmp) = state();
        let (session, _) = state.open_session(request()).expect("open");

        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"branchName\":\"feat/directive\"} --> go".to_string(),
            )
            .expect("begin");
        assert_eq!(task.branch_name.as_deref(), Some("feat/directive"));
        assert!(turn.ignored_directives.is_empty());
        state.finish_prompt(&session);

        for bad in [
            "main",
            "master",
            "HEAD",
            "refs/heads/main",
            "--evil",
            "a..b",
        ] {
            let (turn, task) = state
                .begin_prompt(
                    &session,
                    format!("<!-- workbee: {{\"branchName\":\"{bad}\"}} --> go"),
                )
                .expect("begin");
            assert!(task.branch_name.is_none(), "{bad}");
            assert!(
                turn.ignored_directives[0].starts_with("branchName:"),
                "{bad}: {:?}",
                turn.ignored_directives
            );
            state.finish_prompt(&session);
        }
    }

    #[test]
    fn directive_may_only_narrow_allow_publish_pr() {
        let (state, _tmp) = state();
        let (session, _) = state.open_session(request()).expect("open");

        // Default (ACP) publishing is on; a directive turns it off for this turn only.
        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"allowPublishPr\": false} -->\ngo".to_string(),
            )
            .expect("begin");
        assert!(!turn.allow_publish_pr);
        assert_eq!(task.allow_publish_pr, Some(false));
        state.finish_prompt(&session);

        // The session default survives the narrowed turn.
        let (turn, task) = state
            .begin_prompt(&session, "go again".to_string())
            .expect("begin");
        assert!(turn.allow_publish_pr);
        assert_eq!(task.allow_publish_pr, Some(true));
        state.finish_prompt(&session);

        // The config option narrows the session; a directive then cannot widen it back.
        let resolved = state
            .set_config(&session, ConfigChange::AllowPublishPr(false))
            .expect("switch off");
        assert!(!resolved.allow_publish_pr);
        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"allowPublishPr\": true} -->\ngo".to_string(),
            )
            .expect("begin");
        assert!(!turn.allow_publish_pr);
        assert_eq!(task.allow_publish_pr, Some(false));
        assert!(
            turn.ignored_directives
                .iter()
                .any(|entry| entry.starts_with("allowPublishPr: ")),
            "{:?}",
            turn.ignored_directives
        );
    }

    #[test]
    fn malformed_directives_stay_in_the_prompt_and_are_reported() {
        let (state, _tmp) = state();
        let (session, _) = state.open_session(request()).expect("open");
        let prompt = "<!-- workbee: {not json} --> do it".to_string();
        let (turn, task) = state.begin_prompt(&session, prompt.clone()).expect("begin");
        assert_eq!(task.prompt, prompt);
        assert_eq!(turn.ignored_directives.len(), 1);
        assert!(turn.ignored_directives[0].starts_with("directive: "));
    }

    #[test]
    fn a_prompt_that_is_only_a_directive_is_rejected() {
        let (state, _tmp) = state();
        let (session, _) = state.open_session(request()).expect("open");
        assert!(matches!(
            state.begin_prompt(&session, "<!-- workbee: {\"workId\":\"W\"} -->".to_string()),
            Err(AcpError::Options(_))
        ));
    }

    #[test]
    fn config_changes_re_resolve_and_respect_the_read_only_requirement() {
        let tmp = short_tempdir().expect("tmp");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        let defaults = AcpDefaults::new(workbee_core::AcpConfig {
            default_read_only: true,
            require_read_only: true,
            ..workbee_core::AcpConfig::default()
        })
        .expect("defaults");
        let mut config = WorkbeeConfig::default();
        config.llm.base_url = Some("http://127.0.0.1:4000/v1".to_string());
        let state = ConnectionState::with_defaults(config, BrokerLauncher::new(runtime), defaults);
        let (session, resolved) = state.open_session(request()).expect("open");
        assert!(resolved.read_only);
        assert_eq!(resolved.profile, PolicyProfile::Scout);

        let switched = state
            .set_config(&session, ConfigChange::ReadOnly(true))
            .expect("switch");
        assert!(switched.read_only);
        // The deprecated profile option reaches the same switch.
        let alias = state
            .set_config(&session, ConfigChange::Profile(PolicyProfile::Verifier))
            .expect("legacy switch");
        assert!(alias.read_only);
        assert_eq!(alias.profile, PolicyProfile::Scout);

        let err = state
            .set_config(&session, ConfigChange::ReadOnly(false))
            .expect_err("read-write is refused under require_read_only");
        assert!(err.to_string().contains("read-write"), "{err}");
        let err = state
            .set_config(&session, ConfigChange::Profile(PolicyProfile::Editor))
            .expect_err("the legacy option is refused too");
        assert!(err.to_string().contains("read-write"), "{err}");

        let budget = state
            .set_config(&session, ConfigChange::Budget(Budget::Quick))
            .expect("budget");
        assert!(budget.read_only, "a rejected change is not applied");
        assert_eq!(budget.budget, Budget::Quick);

        state
            .begin_prompt(&session, "hi".to_string())
            .expect("begin");
        assert!(matches!(
            state.set_config(&session, ConfigChange::Budget(Budget::Deep)),
            Err(AcpError::PromptInProgress(_))
        ));
    }

    #[test]
    fn follow_ups_append_the_new_request_after_the_carried_history() {
        let mut history = std::collections::VecDeque::new();
        assert_eq!(with_history(&history, "first", 400, 400, 1_200), "first");
        history.push_back(("first".to_string(), "x".repeat(1_250)));
        let second = with_history(&history, "second", 400, 400, 1_200);
        assert!(
            second.starts_with("Earlier turns of this conversation, oldest first"),
            "{second}"
        );
        assert!(second.contains("[turn 1 request]\nfirst\n"), "{second}");
        assert!(
            second.ends_with("---\nCurrent request:\nsecond"),
            "the new request closes the prompt: {second}"
        );
        assert!(
            second.contains(" …\n"),
            "long results are clipped: {second}"
        );

        // Turn 3 re-sends turn 2's history bytes unchanged, so the provider prefix cache covers
        // the earlier turns and only the appended turn is new.
        let mut later = history.clone();
        later.push_back(("second".to_string(), "answer".to_string()));
        let third = with_history(&later, "third", 400, 400, 1_200);
        let second_history = &second[..second.find("\n---\nCurrent request:\n").expect("boundary")];
        assert!(
            third.starts_with(second_history),
            "earlier turns must be a byte prefix of the next prompt: {third}"
        );
        assert!(third.ends_with("---\nCurrent request:\nthird"), "{third}");
    }

    #[test]
    fn the_newest_carried_request_survives_a_steer_while_older_turns_stay_clipped() {
        // A steer cancels a long delegated task; the turn after it must still read what the
        // interrupted one was asked to do, while older turns keep the small carry budget.
        let older = format!("older: {}", "b".repeat(3_000));
        let newest = format!("task: {}", "a".repeat(12_000));
        let mut history = std::collections::VecDeque::new();
        history.push_back((older.clone(), "older result".to_string()));
        history.push_back((newest.clone(), "session cancelled by broker".to_string()));

        let prompt = with_history(
            &history,
            "steer: report where you are",
            2_000,
            16_000,
            4_000,
        );
        assert!(
            prompt.contains(&format!("[turn 2 request]\n{newest}\n")),
            "the interrupted task stays readable in full: {} chars",
            prompt.chars().count()
        );
        assert!(
            prompt.contains(&format!("[turn 1 request]\n{} …\n", &older[..2_000])),
            "older turns keep the carry_prompt_chars budget"
        );
        assert!(
            prompt.ends_with("---\nCurrent request:\nsteer: report where you are"),
            "the new request still closes the prompt"
        );
    }

    /// A finished editor session that was cancelled mid-task, as the broker reports it.
    fn cancelled_status() -> SessionStatus {
        serde_json::from_value(serde_json::json!({
            "sessionId": "sess_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "state": "finished",
            "stopReason": "cancelled",
            "profile": "editor",
            "steps": 6,
            "maxSteps": 40,
            "createdAt": "2026-01-01T00:00:00Z",
            "elapsedMs": 1_200,
            "queueWaitMs": 0,
            "worktreePath": "/tmp/worktrees/sess_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "branchName": "feat/acp-handoff",
            "changedFiles": [
                {"path": "crates/workbee-acp/src/state.rs", "added": 42, "removed": 3},
                {"path": "crates/workbee-acp/src/agent.rs", "added": 17, "removed": 1}
            ],
            "summary": "session cancelled by broker",
            "cancelRequested": true
        }))
        .expect("status fixture")
    }

    /// One transcript line, as the broker writes it under `<data_dir>/transcripts`.
    fn transcript_entry(role: &str, tool: Option<&str>, content: &str) -> TranscriptEntry {
        serde_json::from_value(serde_json::json!({
            "schemaVersion": 1,
            "ts": "2026-01-01T00:00:00Z",
            "sessionId": "sess_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "runId": "wb_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "step": 6,
            "role": role,
            "toolName": tool,
            "content": content
        }))
        .expect("transcript entry")
    }

    #[test]
    fn an_unfinished_turn_hands_off_steps_branch_and_changed_files() {
        let digest = handoff_digest(&cancelled_status(), None, 4_000);
        assert!(
            digest.starts_with("[incomplete turn] stop_reason=cancelled; steps 6/40"),
            "{digest}"
        );
        assert!(digest.contains("branch: feat/acp-handoff"), "{digest}");
        assert!(
            digest.contains("worktree: /tmp/worktrees/sess_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            "{digest}"
        );
        assert!(
            digest.contains(
                "changed files (2): crates/workbee-acp/src/state.rs, crates/workbee-acp/src/agent.rs"
            ),
            "{digest}"
        );
        assert_ne!(
            digest.trim(),
            "session cancelled by broker",
            "the bare broker summary must not be the whole record"
        );
    }

    #[test]
    fn the_handoff_digest_quotes_the_transcript_progress_tail() {
        let entries = vec![
            transcript_entry("user", None, "refactor the ACP session registry"),
            transcript_entry(
                "assistant",
                Some("execute_code"),
                "I mapped the session registry and am about to run cargo test",
            ),
            transcript_entry(
                "tool",
                Some("execute_code"),
                "cargo check -p workbee-acp\nfinished ok",
            ),
        ];
        let tail = transcript_progress_tail(&entries).expect("progress tail");
        assert!(
            tail.contains("last assistant text: I mapped the session registry"),
            "{tail}"
        );
        assert!(
            tail.contains("last tool execute_code: cargo check -p workbee-acp finished ok"),
            "{tail}"
        );
        let digest = handoff_digest(&cancelled_status(), Some(&tail), 4_000);
        assert!(digest.contains(&tail), "{digest}");
        // A transcript with no assistant or tool text carries nothing to hand off.
        assert!(transcript_progress_tail(&[transcript_entry("user", None, "hi")]).is_none());
    }

    #[test]
    fn the_handoff_digest_stays_inside_its_budget() {
        let long_progress = "progress ".repeat(2_000);
        let digest = handoff_digest(&cancelled_status(), Some(&long_progress), 600);
        assert!(
            digest.chars().count() <= 600,
            "{} chars: {digest}",
            digest.chars().count()
        );
        assert!(digest.starts_with("[incomplete turn]"), "{digest}");
        assert!(digest.contains("last progress:"), "{digest}");
    }

    /// Builds a second connection over the same `data_dir`, as a restarted runtime would.
    fn reconnect(state: &ConnectionState, tmp: &TempDir) -> ConnectionState {
        let mut config = state.config().clone();
        config.storage.data_dir = Some(tmp.path().join("data"));
        ConnectionState::new(
            config,
            BrokerLauncher::new(RuntimePaths::new(tmp.path().join("runtime-reconnect"))),
        )
    }

    #[test]
    fn a_persisted_session_resumes_on_a_new_connection_with_its_history() {
        let (state, tmp) = state();
        let (session, _) = state.open_session(request()).expect("open");
        state
            .set_config(&session, ConfigChange::Budget(Budget::Quick))
            .expect("budget change");
        state
            .begin_prompt(&session, "ship the acp handoff".to_string())
            .expect("begin");
        state.record_turn(&session, "recorded result");

        let record = tmp
            .path()
            .join("data")
            .join("acp-sessions")
            .join(format!("{session}.json"));
        assert!(record.is_file(), "opening a session persists {record:?}");

        let resumed = reconnect(&state, &tmp);
        let resolved = resumed
            .load_session(&session, Path::new("/tmp"))
            .expect("load persisted session");
        assert_eq!(resolved.profile, PolicyProfile::Scout);
        assert_eq!(
            resolved.budget,
            Budget::Quick,
            "settings survive the restart"
        );

        let (_, task) = resumed
            .begin_prompt(&session, "keep going".to_string())
            .expect("prompt after load");
        assert!(
            task.prompt.contains("ship the acp handoff"),
            "the carried request survives: {}",
            task.prompt
        );
        assert!(
            task.prompt.contains("recorded result"),
            "the carried result survives: {}",
            task.prompt
        );
        assert!(
            task.prompt.ends_with("---\nCurrent request:\nkeep going"),
            "the new request closes the resumed prompt: {}",
            task.prompt
        );
    }

    #[test]
    fn session_load_fails_closed_for_unknown_corrupt_and_mismatched_records() {
        let (state, tmp) = state();
        let (session, _) = state.open_session(request()).expect("open");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("mkdir elsewhere");

        assert!(
            matches!(
                reconnect(&state, &tmp).load_session("acp-nope", Path::new("/tmp")),
                Err(AcpError::UnknownSession(_))
            ),
            "an unknown id is not found"
        );
        assert!(
            matches!(
                reconnect(&state, &tmp).load_session("../../etc/passwd", Path::new("/tmp")),
                Err(AcpError::UnknownSession(_))
            ),
            "an id that would escape the session directory is refused"
        );
        assert!(
            matches!(
                reconnect(&state, &tmp).load_session(&session, &elsewhere),
                Err(AcpError::Options(_))
            ),
            "a session only loads for the directory it was created for"
        );

        let record = tmp
            .path()
            .join("data")
            .join("acp-sessions")
            .join(format!("{session}.json"));
        let good = std::fs::read(&record).expect("read record");

        std::fs::write(&record, b"{\"schemaVersion\": 1, ").expect("truncate record");
        assert!(
            matches!(
                reconnect(&state, &tmp).load_session(&session, Path::new("/tmp")),
                Err(AcpError::UnreadableSession(_, _))
            ),
            "a corrupt record fails closed"
        );

        let mut record_json: serde_json::Value = serde_json::from_slice(&good).expect("decode");
        record_json["schemaVersion"] = serde_json::json!(99);
        std::fs::write(&record, serde_json::to_vec(&record_json).expect("encode"))
            .expect("write newer record");
        assert!(
            matches!(
                reconnect(&state, &tmp).load_session(&session, Path::new("/tmp")),
                Err(AcpError::UnreadableSession(_, _))
            ),
            "a record from an unknown schema version fails closed"
        );

        record_json["schemaVersion"] = serde_json::json!(1);
        record_json["sessionId"] = serde_json::json!("acp-someone-else");
        std::fs::write(&record, serde_json::to_vec(&record_json).expect("encode"))
            .expect("write foreign record");
        assert!(
            matches!(
                reconnect(&state, &tmp).load_session(&session, Path::new("/tmp")),
                Err(AcpError::UnreadableSession(_, _))
            ),
            "a record naming another session fails closed"
        );

        std::fs::write(&record, good).expect("restore record");
        assert!(
            reconnect(&state, &tmp)
                .load_session(&session, Path::new("/tmp"))
                .is_ok(),
            "the intact record still loads"
        );
    }

    #[test]
    fn non_git_editor_restriction_defers_to_prompt_so_read_only_can_be_switched() {
        let tmp = short_tempdir().expect("tmp");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        let mut config = WorkbeeConfig::default();
        config.permissions.allow_non_git_editor = false;
        config.llm.base_url = Some("http://127.0.0.1:4000/v1".to_string());
        config.storage.data_dir = Some(tmp.path().join("data"));
        let state = ConnectionState::new(config, BrokerLauncher::new(runtime));

        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).expect("mkdir plain");
        let (session, resolved) = state
            .open_session(SessionRequest {
                cwd: plain,
                options: SessionOptions {
                    read_only: Some(false),
                    ..SessionOptions::default()
                },
                mcp_servers: 0,
                system_prompt_append: Some("Be concise.".to_string()),
                additional_directories: vec![tmp.path().to_path_buf()],
            })
            .expect("session/new succeeds even when non-git editor is disabled");
        assert!(!resolved.read_only);
        assert_eq!(resolved.profile, PolicyProfile::Editor);

        let err = state
            .begin_prompt(&session, "edit file".to_string())
            .expect_err("read-write prompt fails when allow_non_git_editor = false");
        assert!(err.to_string().contains("allow_non_git_editor"), "{err}");

        state
            .set_config(&session, ConfigChange::ReadOnly(true))
            .expect("switch to read-only");
        let (_, task) = state
            .begin_prompt(&session, "inspect".to_string())
            .expect("a read-only prompt succeeds after switching");
        assert_eq!(task.system_prompt_append.as_deref(), Some("Be concise."));
        assert_eq!(task.additional_directories.len(), 1);
    }
}
