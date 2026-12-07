//! Commands over what bees leave in `<data_dir>`: kept worktrees, transcripts and telemetry.
//!
//! They read the files directly, so they work without a broker. Destructive actions (`worktrees
//! drop`) ask a running broker which sessions are still live and refuse to touch those.

use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use workbee_broker::protocol::ListSessionsParams;
use workbee_broker::{RuntimePaths, SingleInstanceLock, WorktreeManager, linked_repo_root};
use workbee_core::{
    PolicyProfile, ResolvedLlmEndpoint, RunTelemetry, StorageLayout, TranscriptEntry,
    TranscriptRole,
};

use crate::context::RuntimeContext;
use crate::ops::{block_on, clip, connect_existing, fail};

fn load() -> Result<RuntimeContext, ExitCode> {
    RuntimeContext::load(None).map_err(|err| fail(format!("configuration error: {err}")))
}

/// How long `live_sessions` waits for a running broker to list its sessions.
const LIVE_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Session ids a running broker still owns.
///
/// Fails closed: the set is empty only when no broker can be running, meaning the socket refuses
/// connections *and* the single-instance lock is free. A broker that holds the lock but does not
/// answer (starting, overloaded or wedged) is an error, so callers that delete never mistake it for
/// "nothing is live".
pub fn live_sessions(context: &RuntimeContext) -> Result<BTreeSet<String>, String> {
    let runtime = context.runtime();
    block_on(async {
        match connect_existing(context).await {
            Ok(Some(mut client)) => {
                let params = ListSessionsParams {
                    include_finished: false,
                };
                let list = tokio::time::timeout(LIVE_QUERY_TIMEOUT, client.list_sessions(params))
                    .await
                    .map_err(|_| {
                        format!(
                            "the broker did not list its sessions within {LIVE_QUERY_TIMEOUT:?}"
                        )
                    })?
                    .map_err(|err| format!("the broker could not list its sessions: {err}"))?;
                Ok(list.sessions.into_iter().map(|s| s.session_id).collect())
            }
            Ok(None) => no_broker_is_running(&runtime),
            Err(err) => Err(format!("cannot reach the broker: {err}")),
        }
    })
    .map_err(|err| err.to_string())?
}

/// Confirms an unreachable socket really means no broker, by taking (and releasing) its lock.
fn no_broker_is_running(runtime: &RuntimePaths) -> Result<BTreeSet<String>, String> {
    if !runtime.dir().exists() {
        return Ok(BTreeSet::new());
    }
    match SingleInstanceLock::try_acquire(runtime.lock_path()) {
        Ok(Some(_released_on_drop)) => Ok(BTreeSet::new()),
        Ok(None) => Err(
            "a broker holds the instance lock but does not accept connections \
                         (it is starting or unresponsive)"
                .to_string(),
        ),
        Err(err) => Err(format!("cannot check the broker lock: {err}")),
    }
}

/// Error for commands that refuse to delete while the live sessions are unknown.
pub fn live_sessions_unknown(err: &str) -> ExitCode {
    fail(format!(
        "cannot tell which sessions are still running ({err}); refusing to delete anything. \
         Check `workbee broker status` or restart it with `workbee broker restart`"
    ))
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

// ---------------------------------------------------------------------------------------------
// worktrees

/// One kept worktree under `<data_dir>/worktrees`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeEntry {
    pub session_id: String,
    pub path: PathBuf,
    pub repo_root: Option<PathBuf>,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub dirty_files: usize,
    pub modified: Option<DateTime<Utc>>,
    /// Whether a running broker still owns the session; `None` when the broker could not say.
    pub live: Option<bool>,
}

fn list_worktrees(layout: &StorageLayout, live: Option<&BTreeSet<String>>) -> Vec<WorktreeEntry> {
    let Ok(entries) = std::fs::read_dir(layout.worktrees_dir()) else {
        return Vec::new();
    };
    let mut out: Vec<WorktreeEntry> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let session_id = entry.file_name().to_str()?.to_string();
            session_id.starts_with("sess_").then_some(())?;
            let path = entry.path();
            let dirty_files = git(&path, &["status", "--porcelain"])
                .map(|status| status.lines().count())
                .unwrap_or(0);
            Some(WorktreeEntry {
                live: live.map(|live| live.contains(&session_id)),
                repo_root: linked_repo_root(&path),
                branch: git(&path, &["rev-parse", "--abbrev-ref", "HEAD"]),
                head: git(&path, &["rev-parse", "--short", "HEAD"]),
                modified: entry
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .ok()
                    .map(DateTime::<Utc>::from),
                dirty_files,
                session_id,
                path,
            })
        })
        .collect();
    out.sort_by_key(|entry| std::cmp::Reverse(entry.modified));
    out
}

/// `workbee worktrees <action>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeAction {
    List { json: bool },
    Diff { session_id: String, stat: bool },
    Drop { session_id: String },
}

/// Runs `workbee worktrees <action>`.
pub fn worktrees(action: WorktreeAction) -> ExitCode {
    let context = match load() {
        Ok(context) => context,
        Err(code) => return code,
    };
    let layout = context.layout().clone();
    match action {
        WorktreeAction::List { json } => {
            // Listing deletes nothing, so an unknown live set only blanks the LIVE column.
            let live = live_sessions(&context)
                .inspect_err(|err| {
                    eprintln!("workbee: cannot tell which sessions are still running ({err})");
                })
                .ok();
            let entries = list_worktrees(&layout, live.as_ref());
            if json {
                return match serde_json::to_string_pretty(&entries) {
                    Ok(text) => {
                        println!("{text}");
                        ExitCode::SUCCESS
                    }
                    Err(err) => fail(err),
                };
            }
            if entries.is_empty() {
                println!(
                    "no kept worktrees under {}",
                    layout.worktrees_dir().display()
                );
                return ExitCode::SUCCESS;
            }
            println!(
                "{:<30} {:<5} {:<32} {:>5}  {:<16} REPO",
                "SESSION", "LIVE", "BRANCH", "DIRTY", "MODIFIED"
            );
            for entry in entries {
                println!(
                    "{:<30} {:<5} {:<32} {:>5}  {:<16} {}",
                    entry.session_id,
                    match entry.live {
                        Some(true) => "yes",
                        Some(false) => "no",
                        None => "?",
                    },
                    clip(entry.branch.as_deref().unwrap_or("?"), 32),
                    entry.dirty_files,
                    entry
                        .modified
                        .map(|at| at.format("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_default(),
                    entry
                        .repo_root
                        .map(|repo| repo.display().to_string())
                        .unwrap_or_else(|| "(not a linked worktree)".to_string()),
                );
            }
            ExitCode::SUCCESS
        }
        WorktreeAction::Diff { session_id, stat } => {
            let path = match worktree_path(&layout, &session_id) {
                Ok(path) => path,
                Err(code) => return code,
            };
            let Some(repo) = linked_repo_root(&path) else {
                return fail(format!("{} is not a linked git worktree", path.display()));
            };
            let repo_head = git(&repo, &["rev-parse", "HEAD"]).unwrap_or_default();
            let base = git(&path, &["merge-base", "HEAD", &repo_head])
                .filter(|base| !base.is_empty())
                .unwrap_or_else(|| "HEAD".to_string());
            println!("# {} vs {}", path.display(), &base[..base.len().min(12)]);
            if let Some(log) = git(&path, &["log", "--oneline", &format!("{base}..HEAD")])
                && !log.is_empty()
            {
                println!("# commits:\n{log}");
            }
            let mut args = vec!["diff", base.as_str()];
            if stat {
                args.push("--stat");
            }
            // Includes uncommitted edits: the working tree is compared with the fork point.
            match Command::new("git")
                .arg("-C")
                .arg(&path)
                .args(&args)
                .status()
            {
                Ok(status) if status.success() => {}
                Ok(status) => return fail(format!("git diff exited with {status}")),
                Err(err) => return fail(err),
            }
            // Files a bee created and never committed are untracked, which `git diff` omits.
            let untracked: Vec<String> =
                git(&path, &["ls-files", "--others", "--exclude-standard"])
                    .map(|out| out.lines().map(str::to_string).collect())
                    .unwrap_or_default();
            if !untracked.is_empty() {
                println!("# new untracked files:");
                for file in &untracked {
                    if stat {
                        println!("  {file}");
                        continue;
                    }
                    // `--no-index` exits 1 when the files differ, which is always the case here.
                    let _ = Command::new("git")
                        .arg("-C")
                        .arg(&path)
                        .args(["diff", "--no-index", "--", "/dev/null", file])
                        .status();
                }
            }
            ExitCode::SUCCESS
        }
        WorktreeAction::Drop { session_id } => {
            let path = match worktree_path(&layout, &session_id) {
                Ok(path) => path,
                Err(code) => return code,
            };
            let live = match live_sessions(&context) {
                Ok(live) => live,
                Err(err) => return live_sessions_unknown(&err),
            };
            if live.contains(&session_id) {
                return fail(format!(
                    "{session_id} is still running; cancel it first (`workbee cancel {session_id}`)"
                ));
            }
            let Some(repo) = linked_repo_root(&path) else {
                return fail(format!("{} is not a linked git worktree", path.display()));
            };
            let manager =
                WorktreeManager::new(&layout, context.config().storage.share_build_caches);
            match manager.remove_path(&repo, &path) {
                Ok(()) => {
                    println!("removed {}", path.display());
                    ExitCode::SUCCESS
                }
                Err(err) => fail(err),
            }
        }
    }
}

/// Whether `value` has the shape of a broker session id (`sess_` + ASCII alphanumerics/`_`).
///
/// An allowlist, so no separator, `..`, NUL or other path syntax can reach a filesystem join.
fn is_session_id(value: &str) -> bool {
    value.strip_prefix("sess_").is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn worktree_path(layout: &StorageLayout, session_id: &str) -> Result<PathBuf, ExitCode> {
    if !is_session_id(session_id) {
        return Err(fail(format!("{session_id} is not a session id")));
    }
    let path = layout.worktree_path(session_id);
    if !path.is_dir() {
        return Err(fail(format!("no kept worktree at {}", path.display())));
    }
    Ok(path)
}

// ---------------------------------------------------------------------------------------------
// transcripts

/// `workbee transcripts <action>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptAction {
    List,
    Show { session_id: String, full: bool },
}

/// Runs `workbee transcripts <action>`.
pub fn transcripts(action: TranscriptAction) -> ExitCode {
    let context = match load() {
        Ok(context) => context,
        Err(code) => return code,
    };
    let layout = context.layout();
    match action {
        TranscriptAction::List => {
            let mode = context.config().storage.retention.transcripts_mode;
            let Ok(entries) = std::fs::read_dir(layout.transcripts_dir()) else {
                println!("no transcripts (transcripts_mode = {mode:?})");
                return ExitCode::SUCCESS;
            };
            let mut files: Vec<(String, u64, Option<DateTime<Utc>>)> = entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry
                        .file_name()
                        .to_str()?
                        .strip_suffix(".jsonl")?
                        .to_string();
                    let meta = entry.metadata().ok()?;
                    Some((
                        name,
                        meta.len(),
                        meta.modified().ok().map(DateTime::<Utc>::from),
                    ))
                })
                .collect();
            files.sort_by_key(|file| std::cmp::Reverse(file.2));
            if files.is_empty() {
                println!("no transcripts (transcripts_mode = {mode:?})");
            }
            for (session, bytes, modified) in files {
                println!(
                    "{session:<30} {:>8}  {}",
                    format!("{} KiB", bytes.div_ceil(1024)),
                    modified
                        .map(|at| at.format("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_default()
                );
            }
            ExitCode::SUCCESS
        }
        TranscriptAction::Show { session_id, full } => {
            if !is_session_id(&session_id) {
                return fail(format!("{session_id} is not a session id"));
            }
            let path = layout.transcript_path(&session_id);
            let file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(err) => return fail(format!("{}: {err}", path.display())),
            };
            for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
                let Ok(entry) = serde_json::from_str::<TranscriptEntry>(&line) else {
                    println!("{line}");
                    continue;
                };
                let role = match entry.role {
                    TranscriptRole::System => "system",
                    TranscriptRole::User => "user",
                    TranscriptRole::Assistant => "assistant",
                    TranscriptRole::Tool => "tool",
                };
                let tool = entry
                    .tool_name
                    .as_deref()
                    .map(|name| format!(" {name}"))
                    .unwrap_or_default();
                println!(
                    "── step {} · {role}{tool} · {}",
                    entry.step,
                    entry.ts.format("%H:%M:%S")
                );
                let skip_system = entry.role == TranscriptRole::System && !full;
                if skip_system {
                    println!(
                        "(frozen system prefix, {} chars; --full shows it)",
                        entry.content.len()
                    );
                } else if full || entry.content.chars().count() <= 2_000 {
                    println!("{}", entry.content);
                } else {
                    println!("{}", clip(&entry.content, 2_000));
                    println!("(truncated; --full shows everything)");
                }
            }
            ExitCode::SUCCESS
        }
    }
}

// ---------------------------------------------------------------------------------------------
// usage

/// Tokens and estimated cost of one (day, model) bucket.
#[derive(Debug, Default, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageRow {
    pub day: String,
    pub model: String,
    pub sessions: u64,
    pub completed: u64,
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    /// Prompt-cache read ratio of the bucket (`cacheRead / input`).
    pub prompt_cache_hit_rate: f64,
    /// `None` when `[llm] pricing` is not configured for the profile.
    pub estimated_usd: Option<f64>,
}

/// Aggregates telemetry records from `since` (inclusive) into per-day, per-model rows.
pub fn aggregate_usage(
    records: impl IntoIterator<Item = RunTelemetry>,
    since: NaiveDate,
    endpoint_for: impl Fn(PolicyProfile) -> Option<ResolvedLlmEndpoint>,
) -> Vec<UsageRow> {
    let mut rows: BTreeMap<(String, String), UsageRow> = BTreeMap::new();
    for record in records {
        let day = record.ended_at.date_naive();
        if day < since {
            continue;
        }
        let key = (day.to_string(), record.model.clone());
        let row = rows.entry(key.clone()).or_insert_with(|| UsageRow {
            day: key.0.clone(),
            model: key.1.clone(),
            ..UsageRow::default()
        });
        row.sessions += 1;
        row.completed += u64::from(record.stop_reason == workbee_core::StopReason::Completed);
        row.input += record.tokens.input;
        row.cache_read += record.tokens.cache_read;
        row.cache_write += record.tokens.cache_write;
        row.output += record.tokens.output;
        if let Some(pricing) = endpoint_for(record.profile).and_then(|endpoint| endpoint.pricing) {
            let cost = pricing.estimate_usd(
                record.tokens.input,
                record.tokens.cache_read,
                record.tokens.cache_write,
                record.tokens.output,
            );
            row.estimated_usd = Some(row.estimated_usd.unwrap_or(0.0) + cost);
        }
    }
    let mut rows: Vec<UsageRow> = rows.into_values().collect();
    for row in &mut rows {
        row.prompt_cache_hit_rate = if row.input == 0 {
            0.0
        } else {
            row.cache_read as f64 / row.input as f64
        };
    }
    rows
}

fn read_telemetry(layout: &StorageLayout) -> Vec<RunTelemetry> {
    let mut records = Vec::new();
    for path in layout.telemetry_files() {
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        records.extend(
            std::io::BufReader::new(file)
                .lines()
                .map_while(Result::ok)
                .filter_map(|line| serde_json::from_str::<RunTelemetry>(&line).ok()),
        );
    }
    records
}

/// Runs `workbee usage`.
pub fn usage(days: u32, json: bool) -> ExitCode {
    let context = match load() {
        Ok(context) => context,
        Err(code) => return code,
    };
    let since = Utc::now().date_naive() - chrono::Days::new(u64::from(days.max(1)) - 1);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let llm = context.config().llm.clone();
    let rows = aggregate_usage(read_telemetry(context.layout()), since, |profile| {
        llm.resolve(profile, home.as_deref())
    });
    if json {
        return match serde_json::to_string_pretty(&rows) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => fail(err),
        };
    }
    if rows.is_empty() {
        println!("no finished sessions in the last {days} day(s)");
        return ExitCode::SUCCESS;
    }
    println!(
        "{:<10} {:<24} {:>8} {:>9} {:>11} {:>11} {:>11} {:>10} {:>7} {:>10}",
        "DAY",
        "MODEL",
        "SESSIONS",
        "COMPLETED",
        "INPUT",
        "CACHED",
        "CACHE-W",
        "OUTPUT",
        "HIT%",
        "EST. USD"
    );
    let mut total = UsageRow::default();
    for row in &rows {
        println!(
            "{:<10} {:<24} {:>8} {:>9} {:>11} {:>11} {:>11} {:>10} {:>6.1}% {:>10}",
            row.day,
            clip(&row.model, 24),
            row.sessions,
            row.completed,
            row.input,
            row.cache_read,
            row.cache_write,
            row.output,
            row.prompt_cache_hit_rate * 100.0,
            row.estimated_usd
                .map(|usd| format!("{usd:.4}"))
                .unwrap_or_else(|| "-".to_string())
        );
        total.sessions += row.sessions;
        total.input += row.input;
        total.cache_read += row.cache_read;
        total.cache_write += row.cache_write;
        total.output += row.output;
        if let Some(usd) = row.estimated_usd {
            total.estimated_usd = Some(total.estimated_usd.unwrap_or(0.0) + usd);
        }
    }
    let total_hit_rate = if total.input == 0 {
        0.0
    } else {
        total.cache_read as f64 / total.input as f64
    };
    println!(
        "total: {} sessions, {} input ({} cached, {} written) + {} output tokens, {:.1}% prompt cache hit{}",
        total.sessions,
        total.input,
        total.cache_read,
        total.cache_write,
        total.output,
        total_hit_rate * 100.0,
        total
            .estimated_usd
            .map(|usd| format!(", ≈ ${usd:.4}"))
            .unwrap_or_else(|| " (set [llm.pricing] for cost estimates)".to_string())
    );
    if let Some(budget) = context.config().limits.daily_token_budget {
        println!("daily budget: {budget} tokens (input + output, all profiles, UTC day)");
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {

    #[test]
    fn only_well_formed_session_ids_reach_a_path() {
        assert!(is_session_id("sess_01JABCDEF"));
        assert!(is_session_id("sess_a_b"));
        for bad in [
            "sess_",
            "01JABC",
            "sess_../x",
            "sess_a/b",
            "sess_a\0b",
            "sess_a.b",
            "sess_ä",
            "SESS_a",
        ] {
            assert!(!is_session_id(bad), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn an_unreachable_broker_counts_as_stopped_only_when_its_lock_is_free() {
        let tmp = tempfile::tempdir().expect("tmp");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        assert_eq!(no_broker_is_running(&runtime), Ok(BTreeSet::new()));

        runtime.ensure_dir().expect("dir");
        let held = SingleInstanceLock::try_acquire(runtime.lock_path())
            .expect("lock")
            .expect("free");
        let err = no_broker_is_running(&runtime).expect_err("a held lock means a broker");
        assert!(err.contains("starting or unresponsive"), "{err}");
        drop(held);
        assert_eq!(no_broker_is_running(&runtime), Ok(BTreeSet::new()));
    }

    use super::*;
    use workbee_core::{LlmConfig, LlmPricing, TokenMetrics};

    fn record(
        day: &str,
        model: &str,
        profile: PolicyProfile,
        input: u64,
        output: u64,
    ) -> RunTelemetry {
        let ended: DateTime<Utc> = format!("{day}T12:00:00Z").parse().expect("date");
        RunTelemetry {
            schema_version: 1,
            run_id: "run_test".to_string(),
            session_id: "sess_test".to_string(),
            project_id: None,
            work_id: None,
            project_root: "/repo".to_string(),
            worktree_path: None,
            branch_name: None,
            base_commit: None,
            completed_commit: None,
            tags: workbee_core::Tags::new(),
            harness: "workbee".to_string(),
            harness_version: "0".to_string(),
            model: model.to_string(),
            profile,
            prompt_prefix_hash: String::new(),
            started_at: ended,
            ended_at: ended,
            duration_ms: 1,
            stop_reason: workbee_core::StopReason::Completed,
            steps: 1,
            max_steps: 1,
            tokens: TokenMetrics {
                input,
                cache_read: 0,
                cache_write: 0,
                output,
            },
            cache: Default::default(),
            code_mode: Default::default(),
            guardrails: Default::default(),
        }
    }

    #[test]
    fn usage_groups_by_day_and_model_and_prices_per_profile() {
        let mut llm = LlmConfig {
            base_url: Some("http://x".to_string()),
            pricing: Some(LlmPricing {
                input_per_mtok: 1.0,
                output_per_mtok: 2.0,
                cache_read_per_mtok: None,
                cache_write_per_mtok: None,
            }),
            ..LlmConfig::default()
        };
        llm.profiles.editor = Some(workbee_core::LlmEndpointOverride {
            model: Some("strong".to_string()),
            pricing: Some(LlmPricing {
                input_per_mtok: 10.0,
                output_per_mtok: 20.0,
                cache_read_per_mtok: None,
                cache_write_per_mtok: None,
            }),
            ..Default::default()
        });
        let records = vec![
            record("2026-12-01", "fast", PolicyProfile::Scout, 1_000_000, 0),
            record("2026-12-01", "fast", PolicyProfile::Scout, 0, 500_000),
            record(
                "2026-12-02",
                "strong",
                PolicyProfile::Editor,
                100_000,
                100_000,
            ),
            record("2026-11-01", "fast", PolicyProfile::Scout, 9, 9),
        ];
        let since = NaiveDate::from_ymd_opt(2026, 12, 1).expect("date");
        let rows = aggregate_usage(records, since, |profile| llm.resolve(profile, None));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].day, "2026-12-01");
        assert_eq!(rows[0].sessions, 2);
        assert_eq!(rows[0].input, 1_000_000);
        assert!((rows[0].estimated_usd.expect("priced") - 2.0).abs() < 1e-9);
        assert_eq!(rows[1].model, "strong");
        assert!((rows[1].estimated_usd.expect("priced") - 3.0).abs() < 1e-9);
    }

    #[test]
    fn usage_reports_cache_writes_and_the_prompt_cache_hit_rate() {
        let llm = LlmConfig {
            base_url: Some("http://x".to_string()),
            pricing: Some(LlmPricing {
                input_per_mtok: 2.0,
                output_per_mtok: 8.0,
                cache_read_per_mtok: Some(0.5),
                cache_write_per_mtok: Some(3.0),
            }),
            ..LlmConfig::default()
        };
        let mut with_cache = record("2026-12-03", "fast", PolicyProfile::Scout, 120, 8);
        with_cache.tokens.cache_read = 100;
        with_cache.tokens.cache_write = 10;
        let since = NaiveDate::from_ymd_opt(2026, 12, 3).expect("date");
        let rows = aggregate_usage(vec![with_cache], since, |profile| {
            llm.resolve(profile, None)
        });
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cache_read, 100);
        assert_eq!(rows[0].cache_write, 10);
        assert!((rows[0].prompt_cache_hit_rate - 100.0 / 120.0).abs() < 1e-9);
        // 10 uncached input + 100 cache reads + 10 cache writes + 8 output tokens.
        let expected = (10.0 * 2.0 + 100.0 * 0.5 + 10.0 * 3.0 + 8.0 * 8.0) / 1_000_000.0;
        assert!((rows[0].estimated_usd.expect("priced") - expected).abs() < 1e-12);
    }
}
