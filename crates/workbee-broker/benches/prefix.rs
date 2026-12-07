//! Frozen prompt-prefix benchmarks: assembly, canonical bytes, rendering, and drift checks.
//!
//! Every session pays for this before its first model call, and a byte of drift here invalidates
//! the provider's KV cache for the whole session, so it is worth measuring on its own.

use criterion::{Criterion, criterion_group, criterion_main};
use workbee_core::prompt::{
    FrozenPrefix, LoadedRules, PrefixCheckResult, PrefixHashGuard, RulesSource,
};
use workbee_core::{estimate_tokens, format_blake3_hash};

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

fn criterion_benchmark(c: &mut Criterion) {
    let rules = rules();
    let prefix = FrozenPrefix::assemble_default(&rules, REPO_SUMMARY);
    let mut guard = PrefixHashGuard::new(&prefix);

    let mut group = c.benchmark_group("prompt_prefix");
    group.bench_function("assemble", |b| {
        b.iter(|| {
            FrozenPrefix::assemble_default(
                std::hint::black_box(&rules),
                std::hint::black_box(REPO_SUMMARY),
            )
        });
    });
    group.bench_function("canonical_bytes", |b| {
        b.iter(|| std::hint::black_box(prefix.canonical_bytes()));
    });
    group.bench_function("render_system_message", |b| {
        b.iter(|| std::hint::black_box(prefix.render_system_message()));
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
