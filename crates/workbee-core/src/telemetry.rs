//! `RunTelemetry` v1 shared contract with SmileWork v0.5 and atomic log rotation writer.
//!
//! Field names, casing, ID formats, and rotation semantics match `.project-doc/workbee-v1-spec.md`
//! §8.2 and §10.1 verbatim.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use ulid::Ulid;

use crate::config::RetentionConfig;
use crate::error::CoreError;
use crate::tags::Tags;
use crate::{PolicyProfile, SCHEMA_VERSION, StopReason};

/// Generates a globally unique `runId` in canonical `wb_<ULID>` format.
pub fn generate_run_id() -> String {
    format!("wb_{}", Ulid::generate())
}

/// Generates a globally unique `sessionId` in canonical `sess_<ULID>` format.
pub fn generate_session_id() -> String {
    format!("sess_{}", Ulid::generate())
}

/// Generates a batch id in `batch_<ULID>` format, grouping related sessions.
pub fn generate_batch_id() -> String {
    format!("batch_{}", Ulid::generate())
}

/// Validates a caller-supplied batch id.
///
/// Batch ids end up in status output, JSON and logs, so they are restricted to the same opaque
/// alphabet as tags: `[A-Za-z0-9_.:-]`, 1 to 64 characters.
pub fn validate_batch_id(batch_id: &str) -> Result<(), CoreError> {
    let valid_len = (1..=64).contains(&batch_id.len());
    let valid_chars = batch_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'));
    if valid_len && valid_chars {
        Ok(())
    } else {
        Err(CoreError::Config(format!(
            "batchId '{batch_id}' must be 1-64 characters of [A-Za-z0-9_.:-]"
        )))
    }
}

/// Validates that `run_id` conforms to `wb_<ULID>` (26-character Crockford Base32 ULID).
pub fn is_valid_run_id(run_id: &str) -> bool {
    let Some(rest) = run_id.strip_prefix("wb_") else {
        return false;
    };
    Ulid::from_string(rest).is_ok()
}

/// Validates that `hash` conforms to `blake3:<64-char-lowercase-hex>`.
pub fn is_valid_blake3_hash(hash: &str) -> bool {
    let Some(hex) = hash.strip_prefix("blake3:") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Shared v1 telemetry record appended to `<data_dir>/telemetry.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunTelemetry {
    pub schema_version: u32,
    pub run_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    pub project_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
    /// `HEAD` of the worktree when the session started; `None` outside a worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    /// `HEAD` when the session ended, only when it differs from [`Self::base_commit`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_commit: Option<String>,
    /// Opaque orchestration tags forwarded verbatim from the caller.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: Tags,
    pub harness: String,
    pub harness_version: String,
    pub model: String,
    pub profile: PolicyProfile,
    pub prompt_prefix_hash: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub duration_ms: u64,
    pub stop_reason: StopReason,
    pub steps: u32,
    pub max_steps: u32,
    pub tokens: TokenMetrics,
    pub cache: CacheMetrics,
    pub code_mode: CodeModeMetrics,
    pub guardrails: GuardrailMetrics,
}

impl RunTelemetry {
    /// Validates contract invariants (`schemaVersion == 1`, `wb_<ULID>`, `blake3:<64-hex>`).
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(CoreError::InvalidContract(format!(
                "expected schemaVersion {SCHEMA_VERSION}, got {}",
                self.schema_version
            )));
        }
        if !is_valid_run_id(&self.run_id) {
            return Err(CoreError::InvalidContract(format!(
                "runId '{}' does not match wb_<ULID>",
                self.run_id
            )));
        }
        if !is_valid_blake3_hash(&self.prompt_prefix_hash) {
            return Err(CoreError::InvalidContract(format!(
                "promptPrefixHash '{}' does not match blake3:<64-char-lowercase-hex>",
                self.prompt_prefix_hash
            )));
        }
        crate::tags::validate_tags(&self.tags)?;
        Ok(())
    }
}

/// Token accounting fields (`RunTelemetry.tokens`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenMetrics {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
}

/// Cache effectiveness fields (`RunTelemetry.cache`).
///
/// Two different caches meet in one record, so the fields name the cache they describe:
/// `hitRate`/`promptCacheReadRatio` are the provider's prompt cache (`cacheRead / input`), and
/// `brokerReadCacheHitRate` is the broker's RAM LRU for read-only tool results.
///
/// Records written before this split stored the broker LRU rate in `hitRate`; a consumer that
/// needs the broker rate for such a record recomputes it from the hit and miss counters instead
/// of trusting the derived rates.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheMetrics {
    /// Prompt-cache read ratio (`cacheRead / input`), kept as `hitRate` for spec §10.1.
    pub hit_rate: f64,
    /// Prompt-cache read ratio (`cacheRead / input`); always equals [`Self::hit_rate`] in records
    /// this version writes.
    #[serde(default)]
    pub prompt_cache_read_ratio: f64,
    pub prefix_drift_count: u32,
    pub broker_read_cache_hits: u64,
    pub broker_read_cache_misses: u64,
    /// Broker RAM LRU hit rate (`hits / (hits + misses)`).
    #[serde(default)]
    pub broker_read_cache_hit_rate: f64,
    /// Inserts the broker read cache rejected because one payload exceeded its byte budget.
    #[serde(default)]
    pub broker_read_cache_rejections: u64,
}

impl CacheMetrics {
    /// Builds the cache metrics of one finished session.
    ///
    /// The provider prompt-cache ratio divides the reported `cacheRead` tokens by the reported
    /// input tokens, which is the total prompt; cached tokens are a subset of that prompt, so a
    /// provider reporting more cached tokens than prompt tokens saturates at a full hit instead of
    /// leaving the `0..=1` range. A session that never called the model reports `0.0` instead of
    /// `NaN`. The broker LRU rate divides its per-session hit and miss counters.
    pub fn new(
        input: u64,
        cache_read: u64,
        prefix_drift_count: u32,
        broker_read_cache_hits: u64,
        broker_read_cache_misses: u64,
        broker_read_cache_rejections: u64,
    ) -> Self {
        let prompt_cache_read_ratio = if input == 0 {
            0.0
        } else {
            cache_read.min(input) as f64 / input as f64
        };
        let broker_requests = broker_read_cache_hits.saturating_add(broker_read_cache_misses);
        let broker_read_cache_hit_rate = if broker_requests == 0 {
            0.0
        } else {
            broker_read_cache_hits as f64 / broker_requests as f64
        };
        Self {
            hit_rate: prompt_cache_read_ratio,
            prompt_cache_read_ratio,
            prefix_drift_count,
            broker_read_cache_hits,
            broker_read_cache_misses,
            broker_read_cache_hit_rate,
            broker_read_cache_rejections,
        }
    }
}

/// Code Mode sandbox counters (`RunTelemetry.codeMode`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeModeMetrics {
    pub search_calls: u32,
    pub exec_calls: u32,
    pub preflight_rejects: u32,
    pub sandbox_oom_kills: u32,
    pub sandbox_timeouts: u32,
    pub host_calls_total: u32,
    pub output_spill_count: u32,
}

/// Guardrail and resource throttling counters (`RunTelemetry.guardrails`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardrailMetrics {
    pub policy_denies: u32,
    pub loop_breaker_trips: u32,
    pub compaction_count: u32,
    pub exec_queue_wait_ms: u64,
    pub ram_throttle_ms: u64,
}

/// Outcome of appending a telemetry record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryAppendResult {
    pub path: PathBuf,
    pub rotated: bool,
    pub bytes_written: usize,
}

/// Append-only `telemetry.jsonl` writer with atomic `rename` rotation (creating a fresh inode).
#[derive(Debug, Clone)]
pub struct TelemetryWriter {
    path: PathBuf,
    max_bytes: u64,
    max_backups: u32,
}

impl TelemetryWriter {
    /// Creates a writer from a `telemetry.jsonl` path and [`RetentionConfig`].
    pub fn new(path: PathBuf, retention: &RetentionConfig) -> Self {
        Self::with_limits(
            path,
            retention.telemetry_max_mb.saturating_mul(1024 * 1024),
            retention.telemetry_max_backups,
        )
    }

    /// Creates a writer with explicit byte limit and backup count (useful for tests).
    pub fn with_limits(path: PathBuf, max_bytes: u64, max_backups: u32) -> Self {
        Self {
            path,
            max_bytes,
            max_backups,
        }
    }

    /// Returns the active `telemetry.jsonl` path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Validates and appends `record` as a single JSON line.
    ///
    /// When the existing file size plus the new line would exceed `max_bytes` (or the existing
    /// file is already `>= max_bytes`), atomically renames `telemetry.jsonl` to
    /// `telemetry.jsonl.1` and creates a brand-new `telemetry.jsonl` file (new inode).
    pub fn append(&self, record: &RunTelemetry) -> Result<TelemetryAppendResult, CoreError> {
        record.validate()?;

        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| CoreError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let mut line = serde_json::to_string(record)?;
        line.push('\n');
        let line_bytes = line.len() as u64;

        let mut rotated = false;
        if let Ok(meta) = std::fs::metadata(&self.path) {
            let current_size = meta.len();
            if self.max_bytes > 0
                && current_size > 0
                && (current_size >= self.max_bytes
                    || current_size.saturating_add(line_bytes) > self.max_bytes)
            {
                self.rotate_files()?;
                rotated = true;
            }
        }

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|source| CoreError::Io {
                path: self.path.clone(),
                source,
            })?;
        file.write_all(line.as_bytes())
            .map_err(|source| CoreError::Io {
                path: self.path.clone(),
                source,
            })?;
        file.flush().map_err(|source| CoreError::Io {
            path: self.path.clone(),
            source,
        })?;

        Ok(TelemetryAppendResult {
            path: self.path.clone(),
            rotated,
            bytes_written: line.len(),
        })
    }

    fn rotate_files(&self) -> Result<(), CoreError> {
        if self.max_backups == 0 {
            if self.path.exists() {
                std::fs::remove_file(&self.path).map_err(|source| CoreError::Io {
                    path: self.path.clone(),
                    source,
                })?;
            }
            return Ok(());
        }

        // Shift older backups upward: .(n-1) -> .n
        for idx in (2..=self.max_backups).rev() {
            let src = backup_path(&self.path, idx - 1);
            let dst = backup_path(&self.path, idx);
            if src.exists() {
                std::fs::rename(&src, &dst)
                    .map_err(|source| CoreError::Io { path: dst, source })?;
            }
        }

        // Atomically rename telemetry.jsonl -> telemetry.jsonl.1
        let first_backup = backup_path(&self.path, 1);
        std::fs::rename(&self.path, &first_backup).map_err(|source| CoreError::Io {
            path: first_backup,
            source,
        })?;

        Ok(())
    }
}

fn backup_path(base: &Path, index: u32) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(format!(".{index}"));
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use tempfile::tempdir;

    #[test]
    fn spec_section_10_1_json_roundtrip_matches_exact_field_set() {
        // The cache block keeps every spec §10.1 field and adds the v0.2 prompt-cache split
        // (`promptCacheReadRatio`, `brokerReadCacheHitRate`, `brokerReadCacheRejections`).
        let spec_json = r#"{
  "schemaVersion": 1,
  "runId": "wb_01J00000000000000000000000",
  "sessionId": "sess_01J00000000000000000000000",
  "projectId": "proj_abc",
  "workId": "W-123",
  "projectRoot": "/path/to/repo",
  "worktreePath": "/Volumes/YourExternalDrive/WorkBeeData/worktrees/sess_01J00000000000000000000000",
  "branchName": "workbee/W-123-sess_01J",
  "harness": "workbee",
  "harnessVersion": "0.1.0",
  "model": "hy4-flash",
  "profile": "editor",
  "promptPrefixHash": "blake3:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
  "startedAt": "2026-12-05T05:00:00Z",
  "endedAt": "2026-12-05T05:00:42Z",
  "durationMs": 42150,
  "stopReason": "completed",
  "steps": 6,
  "maxSteps": 16,
  "tokens": {
    "input": 48200,
    "cacheRead": 44100,
    "cacheWrite": 2100,
    "output": 1350
  },
  "cache": {
    "hitRate": 0.9149,
    "promptCacheReadRatio": 0.9149,
    "prefixDriftCount": 0,
    "brokerReadCacheHits": 14,
    "brokerReadCacheMisses": 3,
    "brokerReadCacheHitRate": 0.8235,
    "brokerReadCacheRejections": 0
  },
  "codeMode": {
    "searchCalls": 1,
    "execCalls": 5,
    "preflightRejects": 1,
    "sandboxOomKills": 0,
    "sandboxTimeouts": 0,
    "hostCallsTotal": 18,
    "outputSpillCount": 1
  },
  "guardrails": {
    "policyDenies": 0,
    "loopBreakerTrips": 0,
    "compactionCount": 0,
    "execQueueWaitMs": 820,
    "ramThrottleMs": 0
  }
}"#;

        let expected_val: serde_json::Value =
            serde_json::from_str(spec_json).expect("parse spec json");
        let parsed: RunTelemetry = serde_json::from_str(spec_json).expect("parse RunTelemetry");
        parsed.validate().expect("valid v1 contract");

        let roundtripped = serde_json::to_value(&parsed).expect("serialize RunTelemetry");

        fn collect_keys(prefix: &str, val: &serde_json::Value, out: &mut BTreeSet<String>) {
            if let Some(obj) = val.as_object() {
                for (k, v) in obj {
                    let path = if prefix.is_empty() {
                        k.clone()
                    } else {
                        format!("{prefix}.{k}")
                    };
                    out.insert(path.clone());
                    collect_keys(&path, v, out);
                }
            }
        }

        let mut expected_keys = BTreeSet::new();
        let mut actual_keys = BTreeSet::new();
        collect_keys("", &expected_val, &mut expected_keys);
        collect_keys("", &roundtripped, &mut actual_keys);

        assert_eq!(actual_keys, expected_keys);
        assert_eq!(roundtripped, expected_val);
    }

    #[test]
    fn legacy_records_without_tags_or_commit_fields_still_deserialize() {
        let legacy = serde_json::json!({
            "schemaVersion": 1,
            "runId": "wb_01J00000000000000000000000",
            "sessionId": "sess_01J00000000000000000000000",
            "projectRoot": "/repo",
            "harness": "workbee",
            "harnessVersion": "0.1.0",
            "model": "fast-model",
            "profile": "scout",
            "promptPrefixHash": format!("blake3:{}", "b".repeat(64)),
            "startedAt": "2026-12-05T05:00:00Z",
            "endedAt": "2026-12-05T05:00:01Z",
            "durationMs": 1,
            "stopReason": "completed",
            "steps": 0,
            "maxSteps": 10,
            "tokens": {"input": 0, "cacheRead": 0, "cacheWrite": 0, "output": 0},
            "cache": {
                "hitRate": 0.0,
                "prefixDriftCount": 0,
                "brokerReadCacheHits": 0,
                "brokerReadCacheMisses": 0
            },
            "codeMode": {
                "searchCalls": 0,
                "execCalls": 0,
                "preflightRejects": 0,
                "sandboxOomKills": 0,
                "sandboxTimeouts": 0,
                "hostCallsTotal": 0,
                "outputSpillCount": 0
            },
            "guardrails": {
                "policyDenies": 0,
                "loopBreakerTrips": 0,
                "compactionCount": 0,
                "execQueueWaitMs": 0,
                "ramThrottleMs": 0
            }
        });

        let parsed: RunTelemetry = serde_json::from_value(legacy).expect("legacy record parses");
        parsed.validate().expect("legacy record stays valid");
        assert_eq!(parsed.schema_version, SCHEMA_VERSION);
        assert!(parsed.tags.is_empty());
        assert_eq!(parsed.base_commit, None);
        assert_eq!(parsed.completed_commit, None);
        // Records written before the prompt-cache split default the new counters to zero.
        assert_eq!(parsed.cache.hit_rate, 0.0);
        assert_eq!(parsed.cache.prompt_cache_read_ratio, 0.0);
        assert_eq!(parsed.cache.broker_read_cache_hit_rate, 0.0);
        assert_eq!(parsed.cache.broker_read_cache_rejections, 0);

        let reserialized = serde_json::to_value(&parsed).expect("serialize");
        let object = reserialized.as_object().expect("object");
        assert!(!object.contains_key("tags"), "empty tags are omitted");
        assert!(!object.contains_key("baseCommit"));
        assert!(!object.contains_key("completedCommit"));
    }

    #[test]
    fn tags_and_commit_fields_roundtrip_when_present() {
        let mut record: RunTelemetry = serde_json::from_value(serde_json::json!({
            "schemaVersion": 1,
            "runId": "wb_01J00000000000000000000000",
            "sessionId": "sess_01J00000000000000000000000",
            "projectRoot": "/repo",
            "harness": "workbee",
            "harnessVersion": "0.1.0",
            "model": "fast-model",
            "profile": "editor",
            "promptPrefixHash": format!("blake3:{}", "c".repeat(64)),
            "startedAt": "2026-12-05T05:00:00Z",
            "endedAt": "2026-12-05T05:00:01Z",
            "durationMs": 1,
            "stopReason": "completed",
            "steps": 1,
            "maxSteps": 10,
            "tokens": {"input": 1, "cacheRead": 0, "cacheWrite": 0, "output": 1},
            "cache": {
                "hitRate": 0.0,
                "prefixDriftCount": 0,
                "brokerReadCacheHits": 0,
                "brokerReadCacheMisses": 0
            },
            "codeMode": {
                "searchCalls": 0,
                "execCalls": 0,
                "preflightRejects": 0,
                "sandboxOomKills": 0,
                "sandboxTimeouts": 0,
                "hostCallsTotal": 0,
                "outputSpillCount": 0
            },
            "guardrails": {
                "policyDenies": 0,
                "loopBreakerTrips": 0,
                "compactionCount": 0,
                "execQueueWaitMs": 0,
                "ramThrottleMs": 0
            }
        }))
        .expect("baseline record");
        record.tags.insert("workId".to_string(), "W-1".to_string());
        record.tags.insert("pr".to_string(), "42".to_string());
        record.base_commit = Some("a".repeat(40));
        record.completed_commit = Some("b".repeat(40));
        record.validate().expect("valid tags");

        let value = serde_json::to_value(&record).expect("serialize");
        assert_eq!(value["tags"]["pr"], "42");
        assert_eq!(value["tags"]["workId"], "W-1");
        assert_eq!(value["baseCommit"], "a".repeat(40));
        let roundtripped: RunTelemetry = serde_json::from_value(value).expect("parse");
        assert_eq!(roundtripped, record);

        let mut invalid = record;
        invalid.tags.insert("bad key".to_string(), "v".to_string());
        assert!(invalid.validate().is_err(), "invalid tags fail validation");
    }

    #[test]
    fn cache_metrics_split_prompt_ratio_from_broker_lru_rate() {
        let metrics = CacheMetrics::new(120, 100, 2, 1, 3, 4);
        assert!((metrics.hit_rate - 100.0 / 120.0).abs() < 1e-9);
        assert!((metrics.prompt_cache_read_ratio - 100.0 / 120.0).abs() < 1e-9);
        assert!((metrics.broker_read_cache_hit_rate - 0.25).abs() < 1e-9);
        assert_eq!(metrics.broker_read_cache_rejections, 4);
        assert_eq!(metrics.prefix_drift_count, 2);

        // A session that never called the model reports zero instead of NaN.
        let idle = CacheMetrics::new(0, 0, 0, 0, 0, 0);
        assert_eq!(idle.hit_rate, 0.0);
        assert_eq!(idle.broker_read_cache_hit_rate, 0.0);
    }

    #[test]
    fn prompt_cache_ratio_stays_within_one_when_the_counters_do_not_nest() {
        // Cached tokens are a subset of the prompt, so the ratio is capped at a full hit rather
        // than left above 1.0 by a provider reporting the cache traffic separately.
        let metrics = CacheMetrics::new(200, 8000, 0, 0, 0, 0);
        assert_eq!(metrics.prompt_cache_read_ratio, 1.0);
        assert_eq!(metrics.hit_rate, 1.0);
    }

    #[test]
    fn generated_run_id_and_hash_validators() {
        let id = generate_run_id();
        assert!(id.starts_with("wb_"));
        assert!(is_valid_run_id(&id));
        assert!(!is_valid_run_id("bad_123"));

        assert!(is_valid_blake3_hash(
            "blake3:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
        ));
        assert!(!is_valid_blake3_hash(
            "blake3:9F86D081884C7D659A2FEAA0C55AD015A3BF4F1B2B0B822CD15D6C15B0F00A08"
        ));
        assert!(!is_valid_blake3_hash("sha256:abcd"));
    }

    #[cfg(unix)]
    #[test]
    fn telemetry_writer_rotates_atomically_with_new_inode() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempdir().expect("dir");
        let path = dir.path().join("telemetry.jsonl");
        let writer = TelemetryWriter::with_limits(path.clone(), 400, 1);

        let make_rec = || RunTelemetry {
            schema_version: SCHEMA_VERSION,
            run_id: generate_run_id(),
            session_id: generate_session_id(),
            project_id: Some("proj_1".to_string()),
            work_id: None,
            project_root: "/repo".to_string(),
            worktree_path: None,
            branch_name: None,
            base_commit: None,
            completed_commit: None,
            tags: BTreeMap::new(),
            harness: "workbee".to_string(),
            harness_version: "0.1.0".to_string(),
            model: "fast-model".to_string(),
            profile: PolicyProfile::Scout,
            prompt_prefix_hash: format!("blake3:{}", "a".repeat(64)),
            started_at: Utc::now(),
            ended_at: Utc::now(),
            duration_ms: 100,
            stop_reason: StopReason::Completed,
            steps: 1,
            max_steps: 10,
            tokens: TokenMetrics::default(),
            cache: CacheMetrics::default(),
            code_mode: CodeModeMetrics::default(),
            guardrails: GuardrailMetrics::default(),
        };

        let first = writer.append(&make_rec()).expect("append 1");
        assert!(!first.rotated);
        let inode_before = std::fs::metadata(&path).expect("meta 1").ino();

        let second = writer.append(&make_rec()).expect("append 2");
        assert!(second.rotated);
        let inode_after = std::fs::metadata(&path).expect("meta 2").ino();
        let backup = dir.path().join("telemetry.jsonl.1");

        assert!(backup.is_file());
        assert_ne!(inode_before, inode_after);
        assert_eq!(
            std::fs::metadata(&backup).expect("backup meta").ino(),
            inode_before
        );
    }
}
