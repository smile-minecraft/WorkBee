//! QuickJS sandbox benchmarks: cold startup, warm execution, parallel engines, and tool search.
//!
//! Each `execute_code` builds a fresh `AsyncRuntime`/`AsyncContext` while reusing one worker
//! thread per engine, so these numbers separate the per-call context cost from the pool cost.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use serde_json::Value;
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;
use workbee_codemode::engine::{CodeModeEngine, ExecuteCodeRequest};
use workbee_codemode::host::{
    ApplyPatchRequest, EditFileRequest, GitShowRequest, HostFuture, HostTools, ListFilesRequest,
    PublishPrRequest, ReadFileRequest, ReadSkillRequest, ReadSpillRequest, RunPresetRequest,
    SearchTextRequest,
};
use workbee_codemode::mcp::McpBridge;
use workbee_codemode::registry::SearchToolsRequest;
use workbee_codemode::sandbox::SandboxConfig;
use workbee_core::{PolicyConfig, PolicyEngine, PolicyProfile, PresetsConfig};

/// Host with no I/O: the benchmarks measure the sandbox, not a filesystem.
#[derive(Debug)]
struct NullHost;

fn null() -> HostFuture<'static, Value> {
    Box::pin(async { Ok(Value::Null) })
}

impl HostTools for NullHost {
    fn read_file(&self, _req: ReadFileRequest) -> HostFuture<'_, Value> {
        null()
    }
    fn search_text(&self, _req: SearchTextRequest) -> HostFuture<'_, Value> {
        null()
    }
    fn list_files(&self, _req: ListFilesRequest) -> HostFuture<'_, Value> {
        null()
    }
    fn read_skill(&self, _req: ReadSkillRequest) -> HostFuture<'_, Value> {
        null()
    }
    fn read_spill(&self, _req: ReadSpillRequest) -> HostFuture<'_, Value> {
        null()
    }
    fn apply_patch(&self, _req: ApplyPatchRequest) -> HostFuture<'_, Value> {
        null()
    }
    fn edit_file(&self, _req: EditFileRequest) -> HostFuture<'_, Value> {
        null()
    }
    fn run_preset(&self, _req: RunPresetRequest) -> HostFuture<'_, Value> {
        null()
    }
    fn git_show(&self, _req: GitShowRequest) -> HostFuture<'_, Value> {
        null()
    }
    fn publish_pr(&self, _req: PublishPrRequest) -> HostFuture<'_, Value> {
        null()
    }
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
}

fn engine(root: &Path) -> CodeModeEngine {
    let policy = PolicyEngine::new(PolicyConfig {
        profile: PolicyProfile::Editor,
        worktree_root: root.to_path_buf(),
        scope_paths: Vec::new(),
        session_temp_dir: None,
        allow_in_place: true,
        network_access: workbee_core::NetworkAccess::Deny,
        presets: PresetsConfig::default(),
        mcp_allowlist: Default::default(),
        extra_read_roots: Vec::new(),
        extra_sensitive_patterns: Vec::new(),
        allow_sensitive_patterns: Vec::new(),
        allow_publish_pr: true,
    })
    .expect("policy");
    CodeModeEngine::with_config(
        Arc::new(policy),
        Arc::new(NullHost),
        Arc::new(McpBridge::empty()),
        SandboxConfig::default(),
    )
}

fn request(code: &str) -> ExecuteCodeRequest {
    ExecuteCodeRequest {
        code: code.to_string(),
    }
}

const SNIPPET: &str = "const values = [1, 2, 3].map((n) => n * n); return values.join(',');";

async fn run_once(engine: &CodeModeEngine) -> bool {
    engine
        .execute_code(&request(SNIPPET), None, CancellationToken::new())
        .await
        .is_ok()
}

fn bench_quickjs(c: &mut Criterion) {
    let tmp = tempfile::tempdir().expect("tmp");
    let rt = runtime();

    let mut startup = c.benchmark_group("quickjs_startup");
    startup
        .sample_size(20)
        .measurement_time(Duration::from_secs(5));
    startup.bench_function("cold_engine_first_execute", |b| {
        b.iter_batched(
            || engine(tmp.path()),
            |engine| {
                std::hint::black_box(
                    rt.block_on(engine.execute_code(
                        &request(SNIPPET),
                        None,
                        CancellationToken::new(),
                    ))
                    .expect("execute"),
                )
            },
            BatchSize::SmallInput,
        );
    });
    startup.finish();

    let warm = engine(tmp.path());
    let mut execute = c.benchmark_group("quickjs_execute");
    execute
        .sample_size(50)
        .measurement_time(Duration::from_secs(5));
    execute.bench_function("warm_engine_execute", |b| {
        b.iter(|| {
            std::hint::black_box(
                rt.block_on(warm.execute_code(&request(SNIPPET), None, CancellationToken::new()))
                    .expect("execute"),
            )
        });
    });
    execute.finish();

    let engines: Vec<CodeModeEngine> = (0..4).map(|_| engine(tmp.path())).collect();
    let mut parallel = c.benchmark_group("quickjs_parallel");
    parallel
        .sample_size(20)
        .measurement_time(Duration::from_secs(5));
    parallel.bench_function("four_engines", |b| {
        b.iter(|| {
            std::hint::black_box(rt.block_on(async {
                let (a, b, c, d) = tokio::join!(
                    run_once(&engines[0]),
                    run_once(&engines[1]),
                    run_once(&engines[2]),
                    run_once(&engines[3])
                );
                [a, b, c, d]
            }))
        });
    });
    parallel.finish();

    let mut search = c.benchmark_group("search_tools");
    search.bench_function("query_read_file", |b| {
        b.iter(|| {
            std::hint::black_box(warm.search_tools(&SearchToolsRequest {
                query: "read file contents".to_string(),
                namespace: None,
            }))
        });
    });
    search.bench_function("query_preset", |b| {
        b.iter(|| {
            std::hint::black_box(warm.search_tools(&SearchToolsRequest {
                query: "run preset command".to_string(),
                namespace: None,
            }))
        });
    });
    search.finish();
}

criterion_group!(benches, bench_quickjs);
criterion_main!(benches);
