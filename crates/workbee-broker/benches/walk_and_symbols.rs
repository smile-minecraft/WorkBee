//! Filesystem-walk and symbol-search baselines on this repository.
//!
//! `walk` times the same `ignore`-crate traversal the broker's fallback walker uses
//! (hidden entries included, `.git/` pruned, results sorted). `candidates` times the
//! `rg -l -i -F --hidden` prefilter `tools.findSymbols` runs before parsing anything, and
//! `parse` times outlining the candidate files' texts with the shared `parse_outline`.
//! Run against the repository root (`CARGO_MANIFEST_DIR/../..`) so the numbers track the
//! real tree instead of a synthetic fixture.

use std::hint::black_box;
use std::path::Path;
use std::process::Command;

use criterion::{Criterion, criterion_group, criterion_main};
use workbee_codemode::host::{OutlineLanguage, parse_outline};

fn repo_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

/// The walker configuration `tools.listFiles`/`findSymbols` share: hidden entries visible,
/// ignore rules applied, symlinks not followed, `.git/` pruned at every level.
fn walk_repo(root: &Path) -> Vec<std::path::PathBuf> {
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .follow_links(false)
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(|entry| entry.file_name() != std::ffi::OsStr::new(".git"));
    let mut files: Vec<std::path::PathBuf> = builder
        .build()
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|ft| ft.is_file()))
        .map(|entry| entry.into_path())
        .collect();
    files.sort();
    files
}

fn bench_walk(c: &mut Criterion) {
    let root = repo_root();
    let mut group = c.benchmark_group("walk_and_symbols");
    group.bench_function("walk_repo", |b| {
        b.iter(|| black_box(walk_repo(&root).len()));
    });
    group.finish();
}

fn bench_candidates(c: &mut Criterion) {
    let root = repo_root();
    let mut group = c.benchmark_group("walk_and_symbols");
    group.bench_function("rg_candidates_walk_files", |b| {
        b.iter(|| {
            let output = Command::new("rg")
                .args(["-l", "-i", "-F", "--hidden", "--glob", "!.git/**", "--"])
                .arg("walk_files")
                .arg(&root)
                .output()
                .expect("rg must be available to bench the candidate prefilter");
            black_box(output.stdout.len())
        });
    });
    group.finish();
}

fn bench_parse(c: &mut Criterion) {
    let root = repo_root();
    // Candidate texts: outlineable files whose contents mention `walk_files`, loaded once
    // so the bench isolates parsing from file I/O.
    let texts: Vec<(OutlineLanguage, String)> = walk_repo(&root)
        .into_iter()
        .filter_map(|path| {
            let language = OutlineLanguage::from_path(&path)?;
            let text = std::fs::read_to_string(&path).ok()?;
            text.to_ascii_lowercase()
                .contains("walk_files")
                .then_some((language, text))
        })
        .collect();
    assert!(!texts.is_empty(), "expected candidate files in the repo");
    let mut group = c.benchmark_group("walk_and_symbols");
    group.bench_function("parse_candidates", |b| {
        b.iter(|| {
            let total: usize = texts
                .iter()
                .map(|(language, text)| parse_outline(text, *language).len())
                .sum();
            black_box(total)
        });
    });
    group.finish();
}

fn criterion_benchmark(c: &mut Criterion) {
    bench_walk(c);
    bench_candidates(c);
    bench_parse(c);
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
