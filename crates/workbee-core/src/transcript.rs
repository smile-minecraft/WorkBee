//! WorkBee Transcript JSONL v1 shared contract with SmileWork v0.5 and conditional writer.
//!
//! Field names and `transcripts_mode` persistence rules match `.project-doc/workbee-v1-spec.md` §10.2.

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::TranscriptsMode;
use crate::error::CoreError;
use crate::telemetry::is_valid_run_id;
use crate::{SCHEMA_VERSION, StopReason, TranscriptRole};

/// Single JSONL line in `<data_dir>/transcripts/<sessionId>.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptEntry {
    pub schema_version: u32,
    pub ts: DateTime<Utc>,
    pub session_id: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    pub step: u32,
    pub role: TranscriptRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    pub content: String,
}

impl TranscriptEntry {
    /// Validates contract invariants (`schemaVersion == 1`, `wb_<ULID>`).
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(CoreError::InvalidContract(format!(
                "expected transcript schemaVersion {SCHEMA_VERSION}, got {}",
                self.schema_version
            )));
        }
        if !is_valid_run_id(&self.run_id) {
            return Err(CoreError::InvalidContract(format!(
                "transcript runId '{}' does not match wb_<ULID>",
                self.run_id
            )));
        }
        Ok(())
    }
}

/// Returns `true` if a session ending with `stop_reason` should persist its transcript under `mode`.
pub fn should_persist_transcript(mode: TranscriptsMode, stop_reason: StopReason) -> bool {
    match mode {
        TranscriptsMode::All => true,
        TranscriptsMode::FailuresOnly => stop_reason != StopReason::Completed,
        TranscriptsMode::Off => false,
    }
}

/// Conditional transcript JSONL writer bound to `<data_dir>/transcripts/`.
#[derive(Debug, Clone)]
pub struct TranscriptWriter {
    transcripts_dir: PathBuf,
    mode: TranscriptsMode,
}

impl TranscriptWriter {
    /// Creates a writer targeting `transcripts_dir` under `mode`.
    pub fn new(transcripts_dir: PathBuf, mode: TranscriptsMode) -> Self {
        Self {
            transcripts_dir,
            mode,
        }
    }

    /// Persists `entries` to `<transcripts_dir>/<session_id>.jsonl` when permitted by `mode` and
    /// `stop_reason`.
    ///
    /// Returns `Ok(Some(path))` when written, or `Ok(None)` when skipped by policy.
    pub fn write_session(
        &self,
        session_id: &str,
        stop_reason: StopReason,
        entries: &[TranscriptEntry],
    ) -> Result<Option<PathBuf>, CoreError> {
        if !should_persist_transcript(self.mode, stop_reason) {
            return Ok(None);
        }

        for entry in entries {
            entry.validate()?;
        }

        std::fs::create_dir_all(&self.transcripts_dir).map_err(|source| CoreError::Io {
            path: self.transcripts_dir.clone(),
            source,
        })?;

        let path = self.transcripts_dir.join(format!("{session_id}.jsonl"));
        let mut file = File::create(&path).map_err(|source| CoreError::Io {
            path: path.clone(),
            source,
        })?;

        for entry in entries {
            let line = serde_json::to_string(entry)?;
            writeln!(file, "{line}").map_err(|source| CoreError::Io {
                path: path.clone(),
                source,
            })?;
        }
        file.flush().map_err(|source| CoreError::Io {
            path: path.clone(),
            source,
        })?;

        Ok(Some(path))
    }

    /// Reads all [`TranscriptEntry`] records from a transcript JSONL file.
    pub fn read_file(path: &Path) -> Result<Vec<TranscriptEntry>, CoreError> {
        let file = File::open(path).map_err(|source| CoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let reader = BufReader::new(file);
        let mut out = Vec::new();
        for line_res in reader.lines() {
            let line = line_res.map_err(|source| CoreError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: TranscriptEntry = serde_json::from_str(trimmed)?;
            out.push(entry);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{generate_run_id, generate_session_id};
    use tempfile::tempdir;

    #[test]
    fn spec_section_10_2_roundtrip_and_optional_tool_name() {
        let raw = r#"{"schemaVersion":1,"ts":"2026-12-05T05:00:05Z","sessionId":"sess_01J00000000000000000000000","runId":"wb_01J00000000000000000000000","workId":"W-123","step":1,"role":"assistant","toolName":"execute_code","content":"const hits = await tools.searchText({ query: 'foo' }); return hits;"}"#;

        let parsed: TranscriptEntry = serde_json::from_str(raw).expect("parse transcript");
        parsed.validate().expect("valid");
        assert_eq!(parsed.role, TranscriptRole::Assistant);
        assert_eq!(parsed.tool_name.as_deref(), Some("execute_code"));

        let reserialized = serde_json::to_value(&parsed).expect("reserialize");
        let expected: serde_json::Value = serde_json::from_str(raw).expect("expected");
        assert_eq!(reserialized, expected);

        // null toolName deserializes to None and is omitted on serialize.
        let with_null = r#"{"schemaVersion":1,"ts":"2026-12-05T05:00:05Z","sessionId":"sess_01J00000000000000000000000","runId":"wb_01J00000000000000000000000","step":0,"role":"user","toolName":null,"content":"hello"}"#;
        let parsed_null: TranscriptEntry = serde_json::from_str(with_null).expect("parse null");
        assert!(parsed_null.tool_name.is_none());
        let out_str = serde_json::to_string(&parsed_null).expect("serialize");
        assert!(!out_str.contains("toolName"));
    }

    #[test]
    fn transcript_roles_serialize_to_all_four_canonical_values() {
        let cases = [
            (TranscriptRole::System, "\"system\""),
            (TranscriptRole::User, "\"user\""),
            (TranscriptRole::Assistant, "\"assistant\""),
            (TranscriptRole::Tool, "\"tool\""),
        ];
        for (role, expected) in cases {
            assert_eq!(serde_json::to_string(&role).expect("ser"), expected);
        }
    }

    #[test]
    fn transcripts_mode_filters_persistence() {
        let dir = tempdir().expect("dir");
        let entry = TranscriptEntry {
            schema_version: SCHEMA_VERSION,
            ts: Utc::now(),
            session_id: generate_session_id(),
            run_id: generate_run_id(),
            work_id: None,
            step: 1,
            role: TranscriptRole::Assistant,
            tool_name: None,
            content: "done".to_string(),
        };

        let w_fail = TranscriptWriter::new(dir.path().to_path_buf(), TranscriptsMode::FailuresOnly);
        assert!(
            w_fail
                .write_session("s1", StopReason::Completed, std::slice::from_ref(&entry))
                .expect("ok")
                .is_none()
        );
        assert!(
            w_fail
                .write_session("s2", StopReason::LoopBreaker, std::slice::from_ref(&entry))
                .expect("ok")
                .is_some()
        );

        let w_all = TranscriptWriter::new(dir.path().to_path_buf(), TranscriptsMode::All);
        assert!(
            w_all
                .write_session("s3", StopReason::Completed, std::slice::from_ref(&entry))
                .expect("ok")
                .is_some()
        );

        let w_off = TranscriptWriter::new(dir.path().to_path_buf(), TranscriptsMode::Off);
        assert!(
            w_off
                .write_session("s4", StopReason::Failed, std::slice::from_ref(&entry))
                .expect("ok")
                .is_none()
        );
    }
}
