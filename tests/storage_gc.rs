//! Storage mountpoint safety, worktree/spill GC, telemetry rotation, and core contract test suite.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::Utc;
use tempfile::tempdir;
use workbee_core::{
    CacheMetrics, CodeModeMetrics, CoreError, DEFAULT_PREVIEW_LINES, DEFAULT_SPILL_THRESHOLD_BYTES,
    DynamicTaskPrompt, EnvOverrides, FrozenPrefix, GuardrailMetrics, MissingDataDirPolicy,
    MountChecker, PolicyConfig, PolicyEngine, PolicyProfile, RetentionConfig, RulesConfig,
    RunTelemetry, SCHEMA_VERSION, SessionSpillGuard, SpillOutcome, StopReason, StorageLayout,
    TelemetryWriter, TokenMetrics, TranscriptEntry, TranscriptRole, TranscriptWriter,
    TranscriptsMode, WorkbeeConfig, generate_run_id, generate_session_id, load_explicit_skills,
    load_project_rules,
};

#[derive(Debug)]
struct StubMountChecker {
    mounted: bool,
}

impl MountChecker for StubMountChecker {
    fn is_separate_mount(&self, _volume_mount_point: &Path) -> Result<bool, CoreError> {
        Ok(self.mounted)
    }
}

#[test]
fn core_schema_version_and_default_profile_match_spec() {
    assert_eq!(SCHEMA_VERSION, 1);
    assert_eq!(PolicyProfile::default(), PolicyProfile::Scout);
}

#[test]
fn data_dir_precedence_and_unmounted_volume_policies() {
    let tmp = tempdir().expect("tmp");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join(".config/workbee")).expect("mkdir");
    std::fs::write(
        home.join(".config/workbee/config.toml"),
        r#"
[storage]
data_dir = "/Volumes/WorkBeeGhostDrive/Data"
on_missing_data_dir = "fail"
"#,
    )
    .expect("write config");

    // Config file specifies unmounted /Volumes/... -> fail policy rejects without mkdir.
    let loaded = WorkbeeConfig::load_with_env(&EnvOverrides {
        workbee_data_dir: None,
        workbee_config: None,
        home_dir: Some(home.clone()),
        ..EnvOverrides::default()
    })
    .expect("load config");
    assert_eq!(
        loaded.raw_data_dir,
        PathBuf::from("/Volumes/WorkBeeGhostDrive/Data")
    );

    let fallback = tmp.path().join("ephemeral");
    let err = StorageLayout::resolve_with_checker(
        loaded.raw_data_dir.clone(),
        MissingDataDirPolicy::Fail,
        loaded.config.storage.retention.clone(),
        &StubMountChecker { mounted: false },
        &fallback,
    )
    .expect_err("unmounted fail must error");
    assert!(matches!(err, CoreError::UnmountedVolume { .. }));
    assert!(!loaded.raw_data_dir.exists());

    // fallback_tmp policy redirects without creating anything under /Volumes/.
    let layout = StorageLayout::resolve_with_checker(
        loaded.raw_data_dir.clone(),
        MissingDataDirPolicy::FallbackTmp,
        loaded.config.storage.retention.clone(),
        &StubMountChecker { mounted: false },
        &fallback,
    )
    .expect("fallback_tmp must succeed");
    assert!(layout.is_ephemeral_fallback());
    assert_eq!(layout.data_dir(), fallback.as_path());
    layout.ensure_dirs().expect("ensure fallback dirs");
    assert!(layout.transcripts_dir().is_dir());
    assert!(!loaded.raw_data_dir.exists());

    // WORKBEE_DATA_DIR overrides config.toml.
    let env_dir = tmp.path().join("env_data");
    let loaded_env = WorkbeeConfig::load_with_env(&EnvOverrides {
        workbee_data_dir: Some(env_dir.clone()),
        workbee_config: None,
        home_dir: Some(home),
        ..EnvOverrides::default()
    })
    .expect("load env");
    assert_eq!(loaded_env.raw_data_dir, env_dir);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_real_statfs_blocks_unmounted_volumes_for_both_policies() {
    let missing_vol = PathBuf::from("/Volumes/WorkBeeNoSuchVolume-test01");
    let missing_data = missing_vol.join("WorkBeeData");

    let err = StorageLayout::resolve(
        missing_data.clone(),
        MissingDataDirPolicy::Fail,
        RetentionConfig::default(),
    )
    .expect_err("real statfs must reject missing volume");
    assert!(matches!(err, CoreError::UnmountedVolume { .. }));
    assert!(!missing_vol.exists());

    let layout = StorageLayout::resolve(
        missing_data.clone(),
        MissingDataDirPolicy::FallbackTmp,
        RetentionConfig::default(),
    )
    .expect("fallback_tmp must succeed on missing volume");
    assert!(layout.is_ephemeral_fallback());
    assert_eq!(
        layout.data_dir(),
        Path::new(workbee_core::EPHEMERAL_FALLBACK_DIR)
    );
    assert!(!missing_vol.exists());
}

#[test]
fn spill_guard_spills_over_6kb_and_cleans_up_on_drop() {
    let data = tempdir().expect("data");
    let layout = StorageLayout::resolve_with_checker(
        data.path().to_path_buf(),
        MissingDataDirPolicy::Fail,
        RetentionConfig::default(),
        &StubMountChecker { mounted: true },
        data.path(),
    )
    .expect("layout");
    layout.ensure_dirs().expect("ensure dirs");

    let spill_dir;
    {
        let mut guard = SessionSpillGuard::new(&layout.spills_dir(), "sess_01JSPILL");
        spill_dir = guard.session_dir().to_path_buf();

        let big: String = (1..=200)
            .map(|i| format!("row-{i:03} abcdefghijklmnopqrstuvwxyz0123456789\n"))
            .collect();
        assert!(big.len() > DEFAULT_SPILL_THRESHOLD_BYTES);

        match guard.spill_if_needed("exec", &big).expect("spill") {
            SpillOutcome::Spilled(preview) => {
                assert_eq!(preview.preview_lines, DEFAULT_PREVIEW_LINES);
                assert_eq!(preview.total_bytes, big.len());
                assert!(preview.path.is_file());
            }
            SpillOutcome::Inline(_) => panic!("expected spilled output"),
        }
        assert!(spill_dir.is_dir());
    }
    assert!(!spill_dir.exists());
}

#[cfg(unix)]
#[test]
fn telemetry_atomic_rotation_creates_backup_and_new_inode() {
    use std::os::unix::fs::MetadataExt;

    let data = tempdir().expect("data");
    let layout = StorageLayout::resolve_with_checker(
        data.path().to_path_buf(),
        MissingDataDirPolicy::Fail,
        RetentionConfig::default(),
        &StubMountChecker { mounted: true },
        data.path(),
    )
    .expect("layout");

    let writer = TelemetryWriter::with_limits(layout.telemetry_path(), 450, 1);

    let make_record = |reason: StopReason| RunTelemetry {
        schema_version: SCHEMA_VERSION,
        run_id: generate_run_id(),
        session_id: generate_session_id(),
        project_id: Some("proj_test".to_string()),
        work_id: Some("W-42".to_string()),
        project_root: "/repo".to_string(),
        worktree_path: None,
        branch_name: None,
        base_commit: None,
        completed_commit: None,
        tags: workbee_core::Tags::new(),
        harness: "workbee".to_string(),
        harness_version: "0.1.0".to_string(),
        model: "fast".to_string(),
        profile: PolicyProfile::Editor,
        prompt_prefix_hash: format!("blake3:{}", "0".repeat(64)),
        started_at: Utc::now(),
        ended_at: Utc::now(),
        duration_ms: 500,
        stop_reason: reason,
        steps: 3,
        max_steps: 16,
        tokens: TokenMetrics::default(),
        cache: CacheMetrics::default(),
        code_mode: CodeModeMetrics::default(),
        guardrails: GuardrailMetrics::default(),
    };

    let r1 = writer
        .append(&make_record(StopReason::Completed))
        .expect("append 1");
    assert!(!r1.rotated);
    let ino1 = std::fs::metadata(layout.telemetry_path())
        .expect("meta 1")
        .ino();

    let r2 = writer
        .append(&make_record(StopReason::Timeout))
        .expect("append 2");
    assert!(r2.rotated);
    let ino2 = std::fs::metadata(layout.telemetry_path())
        .expect("meta 2")
        .ino();
    let backup = layout.telemetry_backup_path(1);
    let backup_ino = std::fs::metadata(&backup).expect("backup meta").ino();

    assert_ne!(ino1, ino2);
    assert_eq!(backup_ino, ino1);
}

#[test]
fn transcripts_gc_enforces_both_age_and_size_limits() {
    let data = tempdir().expect("data");
    let layout = StorageLayout::resolve_with_checker(
        data.path().to_path_buf(),
        MissingDataDirPolicy::Fail,
        RetentionConfig {
            transcripts_mode: TranscriptsMode::All,
            transcripts_max_mb: 50,
            transcripts_max_days: 7,
            ..RetentionConfig::default()
        },
        &StubMountChecker { mounted: true },
        data.path(),
    )
    .expect("layout");
    layout.ensure_dirs().expect("ensure dirs");

    let writer = TranscriptWriter::new(layout.transcripts_dir(), TranscriptsMode::All);
    let now = Utc::now();
    let now_sys: SystemTime = now.into();

    let make_entry = |sid: &str, payload: &str| TranscriptEntry {
        schema_version: SCHEMA_VERSION,
        ts: now,
        session_id: sid.to_string(),
        run_id: generate_run_id(),
        work_id: None,
        step: 1,
        role: TranscriptRole::Tool,
        tool_name: Some("execute_code".to_string()),
        content: payload.to_string(),
    };

    // 1. Expired file (10 days old)
    let p_expired = writer
        .write_session(
            "sess_expired",
            StopReason::Failed,
            &[make_entry("sess_expired", &"x".repeat(300))],
        )
        .expect("write expired")
        .expect("some");
    File::options()
        .write(true)
        .open(&p_expired)
        .expect("open")
        .set_modified(now_sys - Duration::from_secs(10 * 24 * 3600))
        .expect("set mtime");

    // 2. Older non-expired file (3 days old)
    let p_old = writer
        .write_session(
            "sess_old",
            StopReason::Failed,
            &[make_entry("sess_old", &"y".repeat(400))],
        )
        .expect("write old")
        .expect("some");
    File::options()
        .write(true)
        .open(&p_old)
        .expect("open")
        .set_modified(now_sys - Duration::from_secs(3 * 24 * 3600))
        .expect("set mtime");

    // 3. Newest file (1 hour old)
    let p_new = writer
        .write_session(
            "sess_new",
            StopReason::Failed,
            &[make_entry("sess_new", &"z".repeat(400))],
        )
        .expect("write new")
        .expect("some");
    File::options()
        .write(true)
        .open(&p_new)
        .expect("open")
        .set_modified(now_sys - Duration::from_secs(3600))
        .expect("set mtime");

    // Enforce max_age = 7 days and max_bytes = 700 (only enough to keep 1 of the two ~600B files).
    let report = layout
        .gc_transcripts_with_limits(700, Duration::from_secs(7 * 24 * 3600), now)
        .expect("gc");

    assert_eq!(report.removed_files, 2);
    assert!(!p_expired.exists(), "expired transcript must be removed");
    assert!(!p_old.exists(), "older transcript must be evicted by size");
    assert!(p_new.exists(), "newest transcript must survive");
}

#[test]
fn stale_worktree_listing_respects_ttl() {
    let data = tempdir().expect("data");
    let layout = StorageLayout::resolve_with_checker(
        data.path().to_path_buf(),
        MissingDataDirPolicy::Fail,
        RetentionConfig {
            stale_worktree_ttl_mins: 60,
            ..RetentionConfig::default()
        },
        &StubMountChecker { mounted: true },
        data.path(),
    )
    .expect("layout");
    layout.ensure_dirs().expect("ensure dirs");

    let fresh = layout.worktree_path("sess_fresh");
    let stale = layout.worktree_path("sess_stale");
    std::fs::create_dir_all(&fresh).expect("mkdir fresh");
    std::fs::create_dir_all(&stale).expect("mkdir stale");

    // Query with a future clock so only directories older than TTL are reported.
    let future_now = Utc::now() + chrono::Duration::minutes(120);
    let listed = layout.list_stale_worktrees(future_now).expect("list stale");
    assert_eq!(listed, vec![fresh, stale]);
}

#[test]
fn frozen_prefix_consistency_and_policy_guard_end_to_end() {
    let repo = tempdir().expect("repo");
    std::fs::create_dir_all(repo.path().join(".workbee")).expect("mkdir");
    std::fs::write(repo.path().join(".workbee/RULES.md"), "Run tests first.").expect("rules");
    std::fs::write(repo.path().join("AGENTS.md"), "Ignored by default.").expect("agents");
    std::fs::create_dir_all(repo.path().join(".claude/skills/rust")).expect("mkdir skill");
    std::fs::write(
        repo.path().join(".claude/skills/rust/SKILL.md"),
        "Use edition 2024.",
    )
    .expect("skill");

    let cfg = RulesConfig::default();
    let rules = load_project_rules(repo.path(), &cfg).expect("load rules");
    let skills =
        load_explicit_skills(&["rust".to_string()], &cfg, repo.path(), None).expect("load skills");

    let p_a = FrozenPrefix::assemble_default(&rules, "summary");
    let p_b = FrozenPrefix::assemble_default(&rules, "summary");
    assert_eq!(p_a.prefix_hash(), p_b.prefix_hash());

    let tail = DynamicTaskPrompt {
        session_id: generate_session_id(),
        work_id: None,
        profile: PolicyProfile::Scout,
        scope_paths: Vec::new(),
        allowed_presets: Vec::new(),
        worktree_path: repo.path().to_path_buf(),
        skills,
        extra_instructions: None,
        head_sha: None,
        objective: "Inspect repo".to_string(),
        acceptance: Vec::new(),
    };
    assert!(tail.render().contains("Use edition 2024."));
    assert!(!p_a.rules_and_repo_block.contains("Use edition 2024."));

    let engine = PolicyEngine::new(PolicyConfig::scout(repo.path().to_path_buf())).expect("policy");
    assert!(engine.check_read(Path::new(".workbee/RULES.md")).is_ok());
    assert!(engine.check_read(Path::new(".env")).is_err());
    assert!(engine.check_write(Path::new(".workbee/RULES.md")).is_err());
}
