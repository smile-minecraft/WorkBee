//! `ReadCache` micro-benchmarks: whole-file hits, per-file invalidation, and query generations.
//!
//! The cache sits on the hot path of every read-only tool result, so these numbers are the
//! regression baseline for `crates/workbee-broker/src/cache.rs`.

use std::path::Path;
use std::sync::Arc;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use serde_json::json;
use workbee_broker::cache::{CacheEntry, CacheKey, FileKey, FileStamp, ReadCache, SnapshotStamp};

/// Size of the synthetic source file kept resident (typical mid-size source file).
const FILE_BYTES: usize = 256 * 1024;

/// Writes one file and returns its cache key, validation stamp, and resident text.
fn stamped_file(dir: &Path) -> (FileKey, FileStamp, Arc<str>) {
    let path = dir.join("src").join("lib.rs");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    let mut text = String::with_capacity(FILE_BYTES);
    let mut line = 0;
    while text.len() < FILE_BYTES {
        text.push_str(&format!(
            "line {line}: let value = compute({line}); // padded comment\n"
        ));
        line += 1;
    }
    std::fs::write(&path, &text).expect("write");
    let metadata = std::fs::metadata(&path).expect("metadata");
    (
        FileKey::new(dir, &path),
        FileStamp::from_metadata(&metadata),
        Arc::from(text),
    )
}

fn query_key(tool: &str) -> CacheKey {
    CacheKey::new(
        Path::new("/repo"),
        SnapshotStamp::HeadSha("0123456789abcdef".to_string()),
        tool,
        &json!({ "query": "needle", "path": "src" }),
    )
    .expect("cache key")
}

fn bench_file_entries(c: &mut Criterion) {
    let tmp = tempfile::tempdir().expect("tmp");
    let (key, stamp, text) = stamped_file(tmp.path());
    let cache = ReadCache::new(64 * 1024 * 1024);

    let mut group = c.benchmark_group("read_cache_file");
    group.throughput(Throughput::Bytes(FILE_BYTES as u64));

    group.bench_function("insert", |b| {
        b.iter(|| std::hint::black_box(cache.insert_file(key.clone(), stamp, Arc::clone(&text))));
    });
    assert!(cache.insert_file(key.clone(), stamp, Arc::clone(&text)));
    group.bench_function("hit", |b| {
        b.iter(|| std::hint::black_box(cache.file_text(&key, stamp)));
    });
    group.bench_function("invalidate", |b| {
        let workspace = tmp.path().to_path_buf();
        let path = workspace.join("src").join("lib.rs");
        b.iter_batched(
            || cache.insert_file(key.clone(), stamp, Arc::clone(&text)),
            |_| std::hint::black_box(cache.invalidate_file(&workspace, &path)),
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

fn bench_query_entries(c: &mut Criterion) {
    let cache = ReadCache::new(64 * 1024 * 1024);
    let key = query_key("searchText");
    let payload = CacheEntry::new("match: src/lib.rs:42\n".repeat(64));

    let mut group = c.benchmark_group("read_cache_query");
    group.bench_function("insert", |b| {
        b.iter(|| std::hint::black_box(cache.insert_result(key.clone(), payload.clone())));
    });
    assert!(cache.insert_result(key.clone(), payload.clone()));
    group.bench_function("hit", |b| {
        b.iter(|| std::hint::black_box(cache.get_result(&key)));
    });
    group.bench_function("invalidate_generation", |b| {
        b.iter_batched(
            || cache.insert_result(key.clone(), payload.clone()),
            |_| {
                cache.invalidate_search_results(Path::new("/repo"));
                std::hint::black_box(cache.get_result(&key))
            },
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

fn criterion_benchmark(c: &mut Criterion) {
    bench_file_entries(c);
    bench_query_entries(c);
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
