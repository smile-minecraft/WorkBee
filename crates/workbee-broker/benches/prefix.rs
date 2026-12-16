//! Frozen prompt-prefix benchmarks: assembly, canonical bytes, rendering, the dynamic task
//! tail, and drift checks.
//!
//! Every session pays for this before its first model call, and a byte of drift here invalidates
//! the provider's KV cache for the whole session, so it is worth measuring on its own.

use std::path::PathBuf;

use criterion::{Criterion, criterion_group, criterion_main};
use workbee_codemode::ToolRegistry;
use workbee_core::prompt::{
    DynamicTaskPrompt, FrozenPrefix, LoadedRules, LoadedSkill, PrefixCheckResult, PrefixHashGuard,
    RulesSource,
};
use workbee_core::{PolicyProfile, estimate_tokens, format_blake3_hash};

/// Project rules of the size a real `.workbee/RULES.md` reaches.
const RULES: &str = "\
# WorkBee rules

- Work only inside the assigned worktree and scope paths.
- Run the project's verification presets before publishing.
- Keep commits in English, Conventional Commits, with no assistant attribution.
- Never write secrets, tokens, or local data into the repository.
- Prefer rg for searching, read whole files, and edit exactly the matched text.
";

/// Repo structure summary of the size the broker renders for a mid-size workspace.
const REPO_SUMMARY: &str = "\
workbee/
  crates/workbee-broker/src/{agent.rs,cache.rs,llm/,scheduler.rs}
  crates/workbee-codemode/src/{engine.rs,host.rs,sandbox.rs,registry.rs}
  crates/workbee-core/src/{config.rs,prompt.rs,policy.rs,telemetry.rs}
  crates/workbee-cli/src/{main.rs,files.rs,inspect.rs}
  tests/{acp_e2e.rs,codemode_limits.rs,swarm_stress.rs}
";

/// Objective of a typical delegated task.
const OBJECTIVE: &str = "\
Fix the failing integration test, then verify the whole workspace before publishing.";

fn rules() -> LoadedRules {
    LoadedRules {
        source: RulesSource::WorkbeeRules,
        path: None,
        content: RULES.to_string(),
        content_hash: format_blake3_hash(RULES.as_bytes()),
        estimated_tokens: estimate_tokens(RULES),
        truncated: false,
        warnings: Vec::new(),
    }
}

/// The dynamic `User #1` tail a real bee receives, including the skills and instructions one
/// swarm shares.
fn dynamic_tail() -> DynamicTaskPrompt {
    DynamicTaskPrompt {
        session_id: "sess_01J0000000000000000000001".to_string(),
        work_id: Some("W-1".to_string()),
        profile: PolicyProfile::Editor,
        scope_paths: vec!["crates/workbee-core/**".to_string(), "tests/**".to_string()],
        allowed_presets: vec![
            "cargo build".to_string(),
            "cargo clippy".to_string(),
            "cargo fmt".to_string(),
            "cargo test".to_string(),
        ],
        worktree_path: PathBuf::from("/Volumes/Smile-Data/t3-worktrees/workbee/task-1"),
        skills: vec![
            LoadedSkill {
                name: "api-design".to_string(),
                path: PathBuf::from("/skills/api-design/SKILL.md"),
                content: "Keep public signatures stable and documented.".to_string(),
            },
            LoadedSkill {
                name: "rust-style".to_string(),
                path: PathBuf::from("/skills/rust-style/SKILL.md"),
                content: "Prefer explicit error types and no unwrap in library code.".to_string(),
            },
        ],
        extra_instructions: Some("Answer with concise, factual progress notes.".to_string()),
        head_sha: Some("fc5fe84c3ae15f119294f53d22a5340db90010a0".to_string()),
        objective: OBJECTIVE.to_string(),
        acceptance: vec![
            "cargo test --workspace passes".to_string(),
            "cargo clippy --workspace --all-targets -- -D warnings passes".to_string(),
        ],
    }
}

fn criterion_benchmark(c: &mut Criterion) {
    let rules = rules();
    // Block 1b is rendered once per session from the static tool table, so every bee shares it.
    let builtin_block = ToolRegistry::frozen_builtin_signatures();
    let prefix = FrozenPrefix::assemble("system", &rules, REPO_SUMMARY, &builtin_block);
    let mut guard = PrefixHashGuard::new(&prefix);
    let tail = dynamic_tail();

    let mut group = c.benchmark_group("prompt_prefix");
    group.bench_function("builtin_signatures", |b| {
        b.iter(|| std::hint::black_box(ToolRegistry::frozen_builtin_signatures()));
    });
    group.bench_function("assemble", |b| {
        b.iter(|| {
            FrozenPrefix::assemble(
                "system",
                std::hint::black_box(&rules),
                std::hint::black_box(REPO_SUMMARY),
                std::hint::black_box(&builtin_block),
            )
        });
    });
    group.bench_function("canonical_bytes", |b| {
        b.iter(|| std::hint::black_box(prefix.canonical_bytes()));
    });
    group.bench_function("render_system_message", |b| {
        b.iter(|| std::hint::black_box(prefix.render_system_message()));
    });
    group.bench_function("render_dynamic_tail", |b| {
        b.iter(|| std::hint::black_box(tail.render()));
    });
    group.bench_function("guard_check", |b| {
        b.iter(|| {
            let result = guard.check(&prefix);
            debug_assert!(matches!(result, PrefixCheckResult::Stable { .. }));
            std::hint::black_box(result)
        });
    });
    group.finish();
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
