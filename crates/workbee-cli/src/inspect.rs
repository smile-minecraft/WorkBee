//! `workbee inspect`: step-by-step profile of one session from its transcript and telemetry.
//!
//! The two local sources answer different questions. The transcript records the message timeline
//! (roles, tools, timestamps, spilled output markers) but not the provider's per-step token usage;
//! telemetry records one exact token and cache total per run. `inspect` therefore prints the exact
//! totals from telemetry next to a per-step timeline whose token columns are estimates derived
//! from the transcript text (see [`StepRow`]) and labelled as such, never as provider counts.
//!
//! It reads the files directly, so it works without a broker, like `workbee usage`.

use std::io::BufRead;
use std::path::Path;
use std::process::ExitCode;

use chrono::{DateTime, Utc};
use serde::Serialize;
use workbee_core::{
    CodeModeMetrics, GuardrailMetrics, RunTelemetry, StorageLayout, TokenMetrics, TranscriptEntry,
    TranscriptRole, estimate_tokens,
};

use crate::context::RuntimeContext;
use crate::ops::{clip, fail};

/// Prefix a compaction summary entry starts with (see the broker's deterministic compaction).
const COMPACTION_MARKER: &str = "[DETERMINISTIC_COMPACTION]";

/// Marker the broker writes into a spilled `execute_code` result.
const EXECUTE_CODE_SPILL_MARKER: &str = "output spilled (id=";

/// Marker a spilled `runPreset` stream embeds in its JSON result.
const PRESET_SPILL_MARKER: &str = "\"spilled\":[";

/// Whether `value` has the shape of a broker session id (`sess_` + ASCII alphanumerics/`_`).
///
/// An allowlist, so no separator, `..`, NUL or other path syntax can reach a filesystem join.
fn is_session_id(value: &str) -> bool {
    value.strip_prefix("sess_").is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Runs `workbee inspect <sessionId> [--json]`.
pub fn run(session_id: String, json: bool) -> ExitCode {
    if !is_session_id(&session_id) {
        return fail(format!("{session_id} is not a session id"));
    }
    let context = match RuntimeContext::load(None) {
        Ok(context) => context,
        Err(err) => return fail(format!("configuration error: {err}")),
    };
    let report = match build_report(context.layout(), &session_id) {
        Ok(report) => report,
        Err(err) => return fail(err),
    };
    if json {
        return match serde_json::to_string_pretty(&report) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => fail(err),
        };
    }
    report.print();
    ExitCode::SUCCESS
}

/// Exact token, prompt-cache, and broker read-cache totals of the session, summed over its runs.
#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenTotals {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    /// Prompt-cache read ratio (`cacheRead / input`).
    pub prompt_cache_hit_rate: f64,
    pub broker_read_cache_hits: u64,
    pub broker_read_cache_misses: u64,
    /// Broker RAM LRU hit rate (`hits / (hits + misses)`).
    pub broker_read_cache_hit_rate: f64,
    pub broker_read_cache_rejections: u64,
    pub prefix_drift_count: u32,
}

impl TokenTotals {
    fn from_records(records: &[RunTelemetry]) -> Self {
        let mut totals = Self::default();
        for record in records {
            totals.input = totals.input.saturating_add(record.tokens.input);
            totals.cache_read = totals.cache_read.saturating_add(record.tokens.cache_read);
            totals.cache_write = totals.cache_write.saturating_add(record.tokens.cache_write);
            totals.output = totals.output.saturating_add(record.tokens.output);
            totals.broker_read_cache_hits = totals
                .broker_read_cache_hits
                .saturating_add(record.cache.broker_read_cache_hits);
            totals.broker_read_cache_misses = totals
                .broker_read_cache_misses
                .saturating_add(record.cache.broker_read_cache_misses);
            totals.broker_read_cache_rejections = totals
                .broker_read_cache_rejections
                .saturating_add(record.cache.broker_read_cache_rejections);
            totals.prefix_drift_count = totals
                .prefix_drift_count
                .saturating_add(record.cache.prefix_drift_count);
        }
        totals.prompt_cache_hit_rate = ratio(totals.cache_read, totals.input);
        totals.broker_read_cache_hit_rate = ratio(
            totals.broker_read_cache_hits,
            totals
                .broker_read_cache_hits
                .saturating_add(totals.broker_read_cache_misses),
        );
        totals
    }
}

fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

/// One telemetry record of the session (an ACP session can run several turns).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunInfo {
    pub run_id: String,
    pub model: String,
    pub profile: String,
    pub stop_reason: String,
    pub steps: u32,
    pub max_steps: u32,
    pub duration_ms: u64,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub tokens: TokenMetrics,
}

impl RunInfo {
    fn from_record(record: &RunTelemetry) -> Self {
        Self {
            run_id: record.run_id.clone(),
            model: record.model.clone(),
            profile: snake_case(&record.profile),
            stop_reason: snake_case(&record.stop_reason),
            steps: record.steps,
            max_steps: record.max_steps,
            duration_ms: record.duration_ms,
            started_at: record.started_at,
            ended_at: record.ended_at,
            tokens: record.tokens,
        }
    }
}

/// Serializes an enum to the snake_case string telemetry uses on the wire.
fn snake_case(value: &impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        _ => "unknown".to_string(),
    }
}

/// Spill accounting: what telemetry reported, what the transcript still shows, and what is left.
#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpillTotals {
    /// `codeMode.outputSpillCount` summed over the session's telemetry records.
    pub reported: u32,
    /// Tool results in the transcript that point at spilled output.
    pub markers: usize,
    /// Files left in `<data_dir>/spills/<sessionId>/` (normally 0: the guard cleans up on exit).
    pub leftover_files: usize,
    pub leftover_bytes: u64,
}

/// One transcript entry condensed into a timeline row.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepRow {
    pub step: u32,
    pub at: DateTime<Utc>,
    /// Milliseconds since the previous transcript entry (tool latency for `tool` rows, model
    /// latency for `assistant` rows).
    pub elapsed_ms: u64,
    pub role: TranscriptRole,
    pub tool: Option<String>,
    /// UTF-8 bytes of the entry content.
    pub bytes: usize,
    /// Estimated tokens of this entry's own content (`estimate_tokens`, bytes / 4 calibration).
    pub entry_tokens_estimate: usize,
    /// Estimated tokens of the context after this entry; resets at a compaction summary.
    pub context_tokens_estimate: usize,
    /// Spill id when a tool result points at spilled output.
    pub spill: Option<String>,
    /// Whether this entry is a deterministic compaction summary.
    pub compaction: bool,
}

/// Everything `workbee inspect` reports for one session.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectReport {
    pub session_id: String,
    pub runs: Vec<RunInfo>,
    pub tokens: TokenTotals,
    pub code_mode: CodeModeMetrics,
    pub guardrails: GuardrailMetrics,
    pub spills: SpillTotals,
    pub steps: Vec<StepRow>,
}

impl InspectReport {
    /// Prints the report as an operator table plus exact session totals.
    pub fn print(&self) {
        println!("session {}", self.session_id);
        for run in &self.runs {
            println!(
                "run {} · {} · {} · {} · steps {} · {}",
                run.run_id,
                run.model,
                run.profile,
                run.stop_reason,
                crate::status::steps_progress(run.steps, run.max_steps),
                format_ms(run.duration_ms)
            );
        }
        let tokens = &self.tokens;
        println!(
            "tokens   input {} · cacheRead {} · cacheWrite {} · output {}",
            tokens.input, tokens.cache_read, tokens.cache_write, tokens.output
        );
        println!(
            "cache    prompt hit {:.1}% (cacheRead/input) · broker LRU {:.1}% ({} hit / {} miss, {} rejected) · prefix drift {}",
            tokens.prompt_cache_hit_rate * 100.0,
            tokens.broker_read_cache_hit_rate * 100.0,
            tokens.broker_read_cache_hits,
            tokens.broker_read_cache_misses,
            tokens.broker_read_cache_rejections,
            tokens.prefix_drift_count
        );
        let code_mode = &self.code_mode;
        println!(
            "codeMode search {} · exec {} · host calls {} · spilled {} · oom {} · timeouts {} · preflight rejects {}",
            code_mode.search_calls,
            code_mode.exec_calls,
            code_mode.host_calls_total,
            code_mode.output_spill_count,
            code_mode.sandbox_oom_kills,
            code_mode.sandbox_timeouts,
            code_mode.preflight_rejects
        );
        let guardrails = &self.guardrails;
        println!(
            "guardrails compaction {} · policy denies {} · loop breaker {} · exec queue {} · ram throttle {}",
            guardrails.compaction_count,
            guardrails.policy_denies,
            guardrails.loop_breaker_trips,
            format_ms(guardrails.exec_queue_wait_ms),
            format_ms(guardrails.ram_throttle_ms)
        );
        println!(
            "spills   reported {} · transcript markers {} · leftover {} file(s), {}",
            self.spills.reported,
            self.spills.markers,
            self.spills.leftover_files,
            format_bytes(self.spills.leftover_bytes)
        );
        println!();
        println!(
            "{:<4} {:>8} {:<26} {:>8} {:>9} {:>9} {:>9}  FLAGS",
            "STEP", "T+", "ROLE/TOOL", "DUR", "BYTES", "~ENTRY", "~CTX"
        );
        let started = self.steps.first().map(|row| row.at);
        for row in &self.steps {
            let offset = started
                .map(|start| (row.at - start).num_milliseconds().max(0) as u64)
                .unwrap_or(0);
            let label = match &row.tool {
                Some(tool) => format!("{} {tool}", role_label(row.role)),
                None => role_label(row.role).to_string(),
            };
            let mut flags = Vec::new();
            if row.compaction {
                flags.push("compaction".to_string());
            }
            if let Some(spill) = &row.spill {
                flags.push(format!("spill={spill}"));
            }
            println!(
                "{:<4} {:>8} {:<26} {:>8} {:>9} {:>9} {:>9}  {}",
                row.step,
                format_offset(offset),
                clip(&label, 26),
                format_ms(row.elapsed_ms),
                row.bytes,
                row.entry_tokens_estimate,
                row.context_tokens_estimate,
                flags.join(" ")
            );
        }
        println!();
        println!(
            "~ENTRY and ~CTX are estimates from transcript bytes (bytes / 4); exact provider counts are in telemetry."
        );
    }
}

fn role_label(role: TranscriptRole) -> &'static str {
    match role {
        TranscriptRole::System => "system",
        TranscriptRole::User => "user",
        TranscriptRole::Assistant => "assistant",
        TranscriptRole::Tool => "tool",
    }
}

fn format_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1_000.0)
    }
}

fn format_offset(ms: u64) -> String {
    format_ms(ms)
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Builds the report from what is stored under `layout` for `session_id`.
pub fn build_report(layout: &StorageLayout, session_id: &str) -> Result<InspectReport, String> {
    let entries = read_transcript(&layout.transcript_path(session_id))?;
    let records = read_session_telemetry(layout, session_id);
    if entries.is_empty() && records.is_empty() {
        return Err(format!(
            "no transcript or telemetry for {session_id} \
             (it may have been garbage collected, or transcripts_mode is off)"
        ));
    }

    let steps = build_steps(&entries);
    let mut code_mode = CodeModeMetrics::default();
    let mut guardrails = GuardrailMetrics::default();
    for record in &records {
        add_code_mode(&mut code_mode, &record.code_mode);
        add_guardrails(&mut guardrails, &record.guardrails);
    }
    let (leftover_files, leftover_bytes) = leftover_spills(layout, session_id);
    let spills = SpillTotals {
        reported: code_mode.output_spill_count,
        markers: steps.iter().filter(|row| row.spill.is_some()).count(),
        leftover_files,
        leftover_bytes,
    };

    Ok(InspectReport {
        session_id: session_id.to_string(),
        runs: records.iter().map(RunInfo::from_record).collect(),
        tokens: TokenTotals::from_records(&records),
        code_mode,
        guardrails,
        spills,
        steps,
    })
}

fn add_code_mode(total: &mut CodeModeMetrics, next: &CodeModeMetrics) {
    total.search_calls = total.search_calls.saturating_add(next.search_calls);
    total.exec_calls = total.exec_calls.saturating_add(next.exec_calls);
    total.preflight_rejects = total
        .preflight_rejects
        .saturating_add(next.preflight_rejects);
    total.sandbox_oom_kills = total
        .sandbox_oom_kills
        .saturating_add(next.sandbox_oom_kills);
    total.sandbox_timeouts = total.sandbox_timeouts.saturating_add(next.sandbox_timeouts);
    total.host_calls_total = total.host_calls_total.saturating_add(next.host_calls_total);
    total.output_spill_count = total
        .output_spill_count
        .saturating_add(next.output_spill_count);
}

fn add_guardrails(total: &mut GuardrailMetrics, next: &GuardrailMetrics) {
    total.policy_denies = total.policy_denies.saturating_add(next.policy_denies);
    total.loop_breaker_trips = total
        .loop_breaker_trips
        .saturating_add(next.loop_breaker_trips);
    total.compaction_count = total.compaction_count.saturating_add(next.compaction_count);
    total.exec_queue_wait_ms = total
        .exec_queue_wait_ms
        .saturating_add(next.exec_queue_wait_ms);
    total.ram_throttle_ms = total.ram_throttle_ms.saturating_add(next.ram_throttle_ms);
}

fn read_transcript(path: &Path) -> Result<Vec<TranscriptEntry>, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    Ok(std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<TranscriptEntry>(&line).ok())
        .collect())
}

fn read_session_telemetry(layout: &StorageLayout, session_id: &str) -> Vec<RunTelemetry> {
    let mut records = Vec::new();
    for path in layout.telemetry_files() {
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
            if let Ok(record) = serde_json::from_str::<RunTelemetry>(&line)
                && record.session_id == session_id
            {
                records.push(record);
            }
        }
    }
    records.sort_by_key(|record| record.started_at);
    records
}

/// Files the spill guard did not clean up (a crash leaves the session directory behind).
fn leftover_spills(layout: &StorageLayout, session_id: &str) -> (usize, u64) {
    let Ok(entries) = std::fs::read_dir(layout.session_spill_dir(session_id)) else {
        return (0, 0);
    };
    let mut files = 0;
    let mut bytes = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            files += 1;
            bytes += meta.len();
        }
    }
    (files, bytes)
}

/// Condenses the transcript timeline, tracking elapsed time and estimated context growth.
fn build_steps(entries: &[TranscriptEntry]) -> Vec<StepRow> {
    let mut rows = Vec::with_capacity(entries.len());
    let mut previous: Option<DateTime<Utc>> = None;
    let mut context = 0usize;
    // System prefix plus the dynamic task tail: the floor a compaction summary starts from.
    let mut baseline = 0usize;
    for entry in entries {
        let elapsed_ms = previous
            .map(|ts| (entry.ts - ts).num_milliseconds().max(0) as u64)
            .unwrap_or(0);
        previous = Some(entry.ts);
        let entry_tokens = estimate_tokens(&entry.content);
        let compaction =
            entry.role == TranscriptRole::User && entry.content.starts_with(COMPACTION_MARKER);
        if entry.step == 0 {
            context = context.saturating_add(entry_tokens);
            baseline = context;
        } else if compaction {
            context = baseline.saturating_add(entry_tokens);
        } else {
            context = context.saturating_add(entry_tokens);
        }
        rows.push(StepRow {
            step: entry.step,
            at: entry.ts,
            elapsed_ms,
            role: entry.role,
            tool: entry.tool_name.clone(),
            bytes: entry.content.len(),
            entry_tokens_estimate: entry_tokens,
            context_tokens_estimate: context,
            spill: spill_id(&entry.content),
            compaction,
        });
    }
    rows
}

/// Extracts the spill id a tool result points at, in either broker rendering.
fn spill_id(content: &str) -> Option<String> {
    if let Some((_, rest)) = content.split_once(EXECUTE_CODE_SPILL_MARKER) {
        let id = rest
            .split([',', ')', ';', '\n'])
            .next()
            .unwrap_or_default()
            .trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    if let Some(index) = content.find(PRESET_SPILL_MARKER) {
        let rest = &content[index + PRESET_SPILL_MARKER.len()..];
        if let Some(index) = rest.find("\"id\":\"") {
            let rest = &rest[index + "\"id\":\"".len()..];
            let id = rest.split('"').next().unwrap_or_default();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use workbee_core::{
        CacheMetrics, PolicyProfile, StopReason, generate_run_id, generate_session_id,
    };

    fn at(second: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 7, 10, 0, second).unwrap()
    }

    fn entry(
        step: u32,
        role: TranscriptRole,
        tool: Option<&str>,
        content: &str,
    ) -> TranscriptEntry {
        entry_at(step, step, role, tool, content)
    }

    fn entry_at(
        step: u32,
        second: u32,
        role: TranscriptRole,
        tool: Option<&str>,
        content: &str,
    ) -> TranscriptEntry {
        TranscriptEntry {
            schema_version: workbee_core::SCHEMA_VERSION,
            ts: at(second),
            session_id: "sess_test".to_string(),
            run_id: generate_run_id(),
            work_id: None,
            step,
            role,
            tool_name: tool.map(str::to_string),
            content: content.to_string(),
        }
    }

    fn record(input: u64, cache_read: u64, cache_write: u64, output: u64) -> RunTelemetry {
        RunTelemetry {
            schema_version: workbee_core::SCHEMA_VERSION,
            run_id: generate_run_id(),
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
            model: "fast".to_string(),
            profile: PolicyProfile::Editor,
            prompt_prefix_hash: format!("blake3:{}", "a".repeat(64)),
            started_at: at(0),
            ended_at: at(10),
            duration_ms: 10_000,
            stop_reason: StopReason::Completed,
            steps: 3,
            max_steps: 10,
            tokens: TokenMetrics {
                input,
                cache_read,
                cache_write,
                output,
            },
            cache: CacheMetrics::new(input, cache_read, 1, 6, 2, 1),
            code_mode: CodeModeMetrics {
                exec_calls: 2,
                host_calls_total: 4,
                output_spill_count: 1,
                ..CodeModeMetrics::default()
            },
            guardrails: GuardrailMetrics {
                compaction_count: 1,
                ..GuardrailMetrics::default()
            },
        }
    }

    #[test]
    fn only_well_formed_session_ids_reach_a_path() {
        assert!(is_session_id("sess_01JABCDEF"));
        for bad in ["sess_", "01J", "sess_a/b", "sess_a.b", "SESS_a", "sess_ä"] {
            assert!(!is_session_id(bad), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn spill_markers_are_recognized_in_both_renderings() {
        let execute_code = "output spilled (id=0001-execute_code.txt, 7000 bytes, 25 preview \
                            lines; call tools.readSpill({ id: \"0001-execute_code.txt\" })):\nhead";
        assert_eq!(
            spill_id(execute_code).as_deref(),
            Some("0001-execute_code.txt")
        );
        let preset =
            r#"{"exitCode":0,"spilled":[{"id":"0002-runPreset-stdout.txt","bytes":9000}]}"#;
        assert_eq!(
            spill_id(preset).as_deref(),
            Some("0002-runPreset-stdout.txt")
        );
        assert_eq!(spill_id("plain output"), None);
    }

    #[test]
    fn token_totals_sum_runs_and_derive_the_hit_rates() {
        let totals = TokenTotals::from_records(&[record(120, 100, 10, 8), record(80, 40, 0, 2)]);
        assert_eq!(totals.input, 200);
        assert_eq!(totals.cache_read, 140);
        assert_eq!(totals.cache_write, 10);
        assert_eq!(totals.output, 10);
        assert!((totals.prompt_cache_hit_rate - 140.0 / 200.0).abs() < 1e-9);
        assert_eq!(totals.broker_read_cache_hits, 12);
        assert_eq!(totals.broker_read_cache_misses, 4);
        assert!((totals.broker_read_cache_hit_rate - 0.75).abs() < 1e-9);
        assert_eq!(totals.broker_read_cache_rejections, 2);
        assert_eq!(totals.prefix_drift_count, 2);
    }

    #[test]
    fn steps_track_elapsed_time_and_reset_the_context_at_a_compaction() {
        let entries = vec![
            entry_at(0, 0, TranscriptRole::System, None, &"s".repeat(400)),
            entry_at(0, 0, TranscriptRole::User, None, &"u".repeat(40)),
            entry_at(
                1,
                2,
                TranscriptRole::Assistant,
                Some("execute_code"),
                "call",
            ),
            entry_at(
                1,
                3,
                TranscriptRole::Tool,
                Some("execute_code"),
                &"t".repeat(80),
            ),
            entry_at(
                2,
                4,
                TranscriptRole::User,
                None,
                &format!("{COMPACTION_MARKER} prior_turns=4 digest=blake3:deadbeef"),
            ),
        ];
        let rows = build_steps(&entries);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[1].context_tokens_estimate, 110);
        assert_eq!(
            rows[2].elapsed_ms, 2_000,
            "model latency is time since the previous entry"
        );
        assert_eq!(
            rows[3].elapsed_ms, 1_000,
            "tool latency is time since the assistant call"
        );
        assert_eq!(rows[3].context_tokens_estimate, 131);
        assert!(rows[4].compaction);
        // The compaction summary restarts from the frozen baseline plus the summary itself.
        assert_eq!(
            rows[4].context_tokens_estimate,
            110 + rows[4].entry_tokens_estimate
        );
    }

    #[test]
    fn report_aggregates_code_mode_guardrails_and_spills() {
        let tmp = tempfile::tempdir().expect("tmp");
        let layout = StorageLayout::resolve(
            tmp.path().to_path_buf(),
            workbee_core::MissingDataDirPolicy::Fail,
            workbee_core::RetentionConfig::default(),
        )
        .expect("layout");
        layout.ensure_dirs().expect("dirs");
        let session_id = generate_session_id();

        let entries = [
            entry(0, TranscriptRole::System, None, "prefix"),
            entry(
                1,
                TranscriptRole::Tool,
                Some("execute_code"),
                "output spilled (id=0001-execute_code.txt, 7000 bytes, 25 preview lines)",
            ),
        ];
        let transcript = entries
            .iter()
            .map(|entry| serde_json::to_string(entry).expect("entry"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(layout.transcript_path(&session_id), transcript).expect("transcript");

        let mut record = record(120, 100, 10, 8);
        record.session_id = session_id.clone();
        let line = serde_json::to_string(&record).expect("record");
        std::fs::write(layout.telemetry_path(), format!("{line}\n")).expect("telemetry");

        std::fs::create_dir_all(layout.session_spill_dir(&session_id)).expect("spill dir");
        std::fs::write(
            layout.session_spill_dir(&session_id).join("0001.txt"),
            "x".repeat(9),
        )
        .expect("spill file");

        let report = build_report(&layout, &session_id).expect("report");
        assert_eq!(report.runs.len(), 1);
        assert_eq!(report.code_mode.output_spill_count, 1);
        assert_eq!(report.guardrails.compaction_count, 1);
        assert_eq!(report.spills.reported, 1);
        assert_eq!(report.spills.markers, 1);
        assert_eq!(report.spills.leftover_files, 1);
        assert_eq!(report.spills.leftover_bytes, 9);

        let json = serde_json::to_value(&report).expect("json");
        assert_eq!(json["sessionId"], session_id);
        assert_eq!(json["tokens"]["promptCacheHitRate"], 100.0 / 120.0);
        assert_eq!(json["steps"][1]["spill"], "0001-execute_code.txt");

        let report = build_report(&layout, "sess_missing").expect_err("missing session");
        assert!(report.contains("no transcript or telemetry"), "{report}");
    }
}
