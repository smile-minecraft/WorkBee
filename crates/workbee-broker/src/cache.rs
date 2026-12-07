//! RAM-only read cache for read-only tool results.
//!
//! `.project-doc/workbee-v1-spec.md` §6.2 caps the cache at 64 MiB and requires a
//! `(repo_root, head_sha_or_mtime, tool_name, canonical_args_hash)` key. Nothing is ever written to
//! disk, so the cache cannot leak repository content into `data_dir`.
//!
//! Two kinds of entries share one LRU and one byte budget:
//!
//! - **Whole-file text**, keyed by `(workspace_root, canonical_path)` and validated against the
//!   file's `(mtime_ns, size)` stamp. `readFile` slices a line range out of the resident text, so
//!   the next line range of the same file is a hit instead of another read, and a single write
//!   only drops that one file's entry.
//! - **Query results** (`searchText`, `listFiles`, `search_tools`), keyed by [`CacheKey`] and
//!   stamped with the invalidation generation of their workspace. A write bumps that generation,
//!   which retires every query result of that workspace without touching cached file text.
//! - **Parsed symbol outlines** (`getOutline`, `findSymbols`), keyed by `(workspace, path, stamp)`
//!   in a side table with its own byte budget. An outline is only served while the file stamp
//!   still matches, and a write drops the file's outlines outright, so a changed file is
//!   re-parsed instead of replaying the old declaration list.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Mutex};

use lru::LruCache;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::BrokerError;
use crate::protocol::{CacheStatus, canonical_args_hash};
use workbee_codemode::host::OutlineSymbol;

/// Maximum number of resident entries regardless of payload sizes.
pub const DEFAULT_CACHE_ENTRIES: usize = 4096;

/// Largest single file text the cache keeps resident.
///
/// A bigger file is still read for the caller but never cached: one huge file would otherwise
/// flush the whole working set, and re-reading it costs less than evicting everything else.
pub const MAX_CACHED_FILE_BYTES: usize = 8 * 1024 * 1024;

/// Byte budget (estimated from symbol text) of the parsed-outline side table.
///
/// Outlines live outside the shared LRU budget because they are derived data: the file text
/// itself stays in the LRU, and an outline entry is at most a few hundred small structs.
pub const MAX_OUTLINE_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// Validation stamp for a repository snapshot: the HEAD sha when known, else the mtime.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnapshotStamp {
    /// `git rev-parse HEAD` of the repository root when the path is a git work tree.
    HeadSha(String),
    /// Filesystem mtime of `repo_root` in nanoseconds since the Unix epoch.
    MtimeNanos(u64),
}

/// Cache key of one read-only query result.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheKey {
    /// Canonicalized repository root or worktree root the read happened in.
    pub repo_root: String,
    /// Snapshot stamp that invalidates stale results.
    pub snapshot: SnapshotStamp,
    /// Tool name (`readFile`, `searchText`, `search_tools`, or an MCP tool id).
    pub tool_name: String,
    /// `blake3:<hex>` of the canonically re-serialized tool arguments.
    pub canonical_args_hash: String,
}

impl CacheKey {
    /// Builds a key from its parts, hashing `args` canonically.
    pub fn new(
        repo_root: &Path,
        snapshot: SnapshotStamp,
        tool_name: &str,
        args: &Value,
    ) -> Result<Self, BrokerError> {
        Ok(Self {
            repo_root: repo_root.to_string_lossy().into_owned(),
            snapshot,
            tool_name: tool_name.to_string(),
            canonical_args_hash: canonical_args_hash(args)?,
        })
    }
}

/// One cached read-only result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheEntry {
    /// Raw result bytes as returned to the caller (UTF-8 or binary payload).
    pub payload: Vec<u8>,
}

impl CacheEntry {
    /// Wraps raw result bytes.
    pub fn new(payload: impl Into<Vec<u8>>) -> Self {
        Self {
            payload: payload.into(),
        }
    }

    /// Returns the resident payload size in bytes.
    pub fn len(&self) -> usize {
        self.payload.len()
    }

    /// Returns `true` when the payload is empty.
    pub fn is_empty(&self) -> bool {
        self.payload.is_empty()
    }
}

/// Validity stamp of one file: `(mtime_ns, size)` taken from its metadata.
///
/// The stamp is what makes a same-session edit visible to a later `readFile`: the cache key is the
/// canonical path alone, and a lookup only counts as a hit when the resident stamp still matches
/// the file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileStamp {
    mtime_nanos: u64,
    size_bytes: u64,
}

impl FileStamp {
    /// Builds the stamp of a file from its metadata.
    pub fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        let mtime_nanos = metadata
            .modified()
            .ok()
            .and_then(|modified| {
                modified
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|elapsed| elapsed.as_nanos() as u64)
            })
            .unwrap_or(0);
        Self {
            mtime_nanos,
            size_bytes: metadata.len(),
        }
    }
}

/// Key of one whole-file cache entry: the workspace it was read from plus its canonical path.
///
/// The workspace root namespaces the entry, so two worktrees stay independent even before the
/// canonical path (which is already absolute) is considered.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FileKey {
    workspace_root: String,
    canonical_path: String,
}

impl FileKey {
    /// Builds a key from the session workspace root and a canonical file path.
    pub fn new(workspace_root: &Path, canonical_path: &Path) -> Self {
        Self {
            workspace_root: workspace_root.to_string_lossy().into_owned(),
            canonical_path: canonical_path.to_string_lossy().into_owned(),
        }
    }
}

/// One resident entry of the shared LRU.
#[derive(Debug, Clone)]
enum EntryBody {
    /// Whole-file text plus the stamp it was read under.
    File(FileStamp, Arc<str>),
    /// Query result plus the workspace generation it was computed under.
    Result(u64, CacheEntry),
}

impl EntryBody {
    fn len(&self) -> usize {
        match self {
            Self::File(_, text) => text.len(),
            Self::Result(_, entry) => entry.len(),
        }
    }
}

/// Distinguishes the two kinds of entries inside the single LRU.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum SlotKey {
    File(FileKey),
    Result(CacheKey),
}

/// One cached outline with its estimated byte size (see [`outline_estimated_bytes`]).
type OutlineEntry = (usize, Arc<Vec<OutlineSymbol>>);

#[derive(Debug)]
struct CacheState {
    entries: LruCache<SlotKey, EntryBody>,
    bytes: usize,
    generations: HashMap<String, u64>,
    hits: u64,
    misses: u64,
    evictions: u64,
    rejections: u64,
    /// Parsed outlines by `(file key, stamp)` with their estimated byte size.
    outlines: HashMap<(FileKey, FileStamp), OutlineEntry>,
    outline_bytes: usize,
}

impl CacheState {
    fn new(capacity_entries: usize) -> Self {
        let capacity = NonZeroUsize::new(capacity_entries.max(1)).expect("non-zero capacity");
        Self {
            entries: LruCache::new(capacity),
            bytes: 0,
            generations: HashMap::new(),
            hits: 0,
            misses: 0,
            evictions: 0,
            rejections: 0,
            outlines: HashMap::new(),
            outline_bytes: 0,
        }
    }

    /// Returns the invalidation generation of `workspace_root` (0 before the first write).
    fn generation(&self, workspace_root: &str) -> u64 {
        self.generations.get(workspace_root).copied().unwrap_or(0)
    }

    /// Advances the invalidation generation of `workspace_root` and returns the new value.
    fn bump_generation(&mut self, workspace_root: &str) -> u64 {
        let next = self.generation(workspace_root).saturating_add(1);
        self.generations.insert(workspace_root.to_string(), next);
        next
    }

    /// Drops one slot and its bytes.
    fn remove(&mut self, slot: &SlotKey) -> Option<EntryBody> {
        let entry = self.entries.pop(slot)?;
        self.bytes = self.bytes.saturating_sub(entry.len());
        Some(entry)
    }

    /// Inserts `body`, evicting LRU entries until `capacity` is respected.
    fn insert(&mut self, slot: SlotKey, body: EntryBody, capacity: usize) -> bool {
        let size = body.len();
        if size > capacity {
            self.rejections += 1;
            return false;
        }
        self.remove(&slot);
        while self.bytes.saturating_add(size) > capacity {
            let Some((_, evicted)) = self.entries.pop_lru() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(evicted.len());
            self.evictions += 1;
        }
        self.bytes = self.bytes.saturating_add(size);
        self.entries.put(slot, body);
        true
    }
}

/// Size-bounded, RAM-only LRU cache for whole file text and read-only query results.
#[derive(Debug)]
pub struct ReadCache {
    capacity_bytes: usize,
    state: Mutex<CacheState>,
}

impl ReadCache {
    /// Creates a cache bounded to `capacity_bytes` with [`DEFAULT_CACHE_ENTRIES`] entries.
    pub fn new(capacity_bytes: usize) -> Self {
        Self::with_entry_capacity(capacity_bytes, DEFAULT_CACHE_ENTRIES)
    }

    /// Creates a cache with explicit byte and entry ceilings.
    pub fn with_entry_capacity(capacity_bytes: usize, capacity_entries: usize) -> Self {
        Self {
            capacity_bytes,
            state: Mutex::new(CacheState::new(capacity_entries)),
        }
    }

    /// Returns the configured byte budget.
    pub fn capacity_bytes(&self) -> usize {
        self.capacity_bytes
    }

    /// Returns the resident whole-file text of `key` when `stamp` still matches the file on disk.
    ///
    /// A stamp mismatch drops the stale entry and reports a miss, so a caller that just wrote the
    /// file never replays pre-write bytes.
    pub fn file_text(&self, key: &FileKey, stamp: FileStamp) -> Option<Arc<str>> {
        let mut state = self.state.lock().ok()?;
        let slot = SlotKey::File(key.clone());
        let resident = match state.entries.get(&slot) {
            Some(EntryBody::File(resident_stamp, text)) => {
                Some((*resident_stamp, Arc::clone(text)))
            }
            _ => None,
        };
        match resident {
            Some((resident_stamp, text)) if resident_stamp == stamp => {
                state.hits += 1;
                Some(text)
            }
            Some(_) => {
                state.remove(&slot);
                state.misses += 1;
                None
            }
            None => {
                state.misses += 1;
                None
            }
        }
    }

    /// Caches whole-file text under `key`, replacing any previous version of that file.
    ///
    /// Returns `false` (and counts a rejection) when the text exceeds the byte budget or
    /// [`MAX_CACHED_FILE_BYTES`], leaving the rest of the cache untouched.
    pub fn insert_file(&self, key: FileKey, stamp: FileStamp, text: Arc<str>) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if text.len() > MAX_CACHED_FILE_BYTES {
            state.rejections += 1;
            return false;
        }
        state.insert(
            SlotKey::File(key),
            EntryBody::File(stamp, text),
            self.capacity_bytes,
        )
    }

    /// Returns the parsed outline of `key` when `stamp` still matches the file on disk.
    ///
    /// Outline lookups stay out of the hit/miss counters: those track the shared file-text and
    /// query-result LRU, and an outline hit deliberately avoids even that lookup.
    pub fn outline(&self, key: &FileKey, stamp: FileStamp) -> Option<Arc<Vec<OutlineSymbol>>> {
        let state = self.state.lock().ok()?;
        state
            .outlines
            .get(&(key.clone(), stamp))
            .map(|(_, symbols)| Arc::clone(symbols))
    }

    /// Caches a parsed outline under `(key, stamp)`, replacing any previous version.
    ///
    /// The side table is bounded by [`MAX_OUTLINE_CACHE_BYTES`] (estimated from symbol text);
    /// exceeding it drops every outline instead of picking favourites, because a miss only
    /// costs one re-parse of a file whose text is usually resident already. An outline larger
    /// than the whole budget is simply not stored.
    pub fn insert_outline(&self, key: FileKey, stamp: FileStamp, symbols: Arc<Vec<OutlineSymbol>>) {
        let estimated = outline_estimated_bytes(&symbols);
        if estimated > MAX_OUTLINE_CACHE_BYTES {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if let Some((previous, _)) = state.outlines.remove(&(key.clone(), stamp)) {
            state.outline_bytes = state.outline_bytes.saturating_sub(previous);
        }
        if state.outline_bytes.saturating_add(estimated) > MAX_OUTLINE_CACHE_BYTES {
            state.outlines.clear();
            state.outline_bytes = 0;
        }
        state.outline_bytes += estimated;
        state.outlines.insert((key, stamp), (estimated, symbols));
    }

    /// Looks up a query result, recording a hit or miss.
    ///
    /// Results computed before the workspace's last invalidation are stale: they are dropped and
    /// reported as a miss.
    pub fn get_result(&self, key: &CacheKey) -> Option<CacheEntry> {
        let mut state = self.state.lock().ok()?;
        let generation = state.generation(&key.repo_root);
        let slot = SlotKey::Result(key.clone());
        let resident = match state.entries.get(&slot) {
            Some(EntryBody::Result(resident_generation, entry)) => {
                Some((*resident_generation, entry.clone()))
            }
            _ => None,
        };
        match resident {
            Some((resident_generation, entry)) if resident_generation == generation => {
                state.hits += 1;
                Some(entry)
            }
            Some(_) => {
                state.remove(&slot);
                state.misses += 1;
                None
            }
            None => {
                state.misses += 1;
                None
            }
        }
    }

    /// Inserts a query result stamped with the workspace's current generation.
    ///
    /// A payload larger than the whole budget is rejected instead of flushing the cache.
    pub fn insert_result(&self, key: CacheKey, entry: CacheEntry) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let generation = state.generation(&key.repo_root);
        state.insert(
            SlotKey::Result(key),
            EntryBody::Result(generation, entry),
            self.capacity_bytes,
        )
    }

    /// Drops one file's cached text and retires this workspace's query results.
    ///
    /// Returns how many file entries were removed. Other files of the same workspace keep their
    /// cached text: their stamps already prove whether they changed.
    pub fn invalidate_file(&self, workspace_root: &Path, canonical_path: &Path) -> usize {
        let Ok(mut state) = self.state.lock() else {
            return 0;
        };
        let file_key = FileKey::new(workspace_root, canonical_path);
        let removed = state.remove(&SlotKey::File(file_key.clone())).is_some() as usize;
        // The stamp check would already miss, but dropping now keeps the side table small and
        // makes the invalidation visible to `status`-style inspections.
        let stale: Vec<(FileKey, FileStamp)> = state
            .outlines
            .keys()
            .filter(|(key, _)| key == &file_key)
            .cloned()
            .collect();
        for outline_key in stale {
            if let Some((estimated, _)) = state.outlines.remove(&outline_key) {
                state.outline_bytes = state.outline_bytes.saturating_sub(estimated);
            }
        }
        state.bump_generation(&workspace_root.to_string_lossy());
        removed
    }

    /// Retires the query results of `workspace_root` without touching cached file text.
    ///
    /// Used after a command that may have rewritten arbitrary files (a mutating `runPreset`):
    /// file text revalidates itself through its stamp, only query answers need to be recomputed.
    pub fn invalidate_search_results(&self, workspace_root: &Path) -> u64 {
        let Ok(mut state) = self.state.lock() else {
            return 0;
        };
        state.bump_generation(&workspace_root.to_string_lossy())
    }

    /// Drops every entry cached for `workspace_root` and returns how many were removed.
    ///
    /// Reserved for operations that can rewrite the working tree wholesale (a branch move during
    /// `publishPr`); per-file writes use [`Self::invalidate_file`] instead.
    pub fn invalidate_workspace(&self, workspace_root: &Path) -> usize {
        let root = workspace_root.to_string_lossy().into_owned();
        let Ok(mut state) = self.state.lock() else {
            return 0;
        };
        let doomed: Vec<SlotKey> = state
            .entries
            .iter()
            .filter(|(slot, _)| match slot {
                SlotKey::File(key) => key.workspace_root == root,
                SlotKey::Result(key) => key.repo_root == root,
            })
            .map(|(slot, _)| slot.clone())
            .collect();
        let removed = doomed.len();
        for slot in doomed {
            state.remove(&slot);
        }
        let stale_outlines: Vec<(FileKey, FileStamp)> = state
            .outlines
            .keys()
            .filter(|(key, _)| key.workspace_root == root)
            .cloned()
            .collect();
        for outline_key in stale_outlines {
            if let Some((estimated, _)) = state.outlines.remove(&outline_key) {
                state.outline_bytes = state.outline_bytes.saturating_sub(estimated);
            }
        }
        state.bump_generation(&root);
        removed
    }

    /// Returns live cache statistics.
    pub fn status(&self) -> CacheStatus {
        match self.state.lock() {
            Ok(state) => CacheStatus {
                entries: state.entries.len(),
                bytes: state.bytes,
                capacity_bytes: self.capacity_bytes,
                hits: state.hits,
                misses: state.misses,
                evictions: state.evictions,
            },
            Err(_) => CacheStatus {
                entries: 0,
                bytes: 0,
                capacity_bytes: self.capacity_bytes,
                hits: 0,
                misses: 0,
                evictions: 0,
            },
        }
    }

    /// Returns `(hits, misses)` since construction.
    pub fn hit_miss_counts(&self) -> (u64, u64) {
        let status = self.status();
        (status.hits, status.misses)
    }

    /// Drops every resident entry while keeping cumulative counters.
    pub fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.entries.clear();
            state.bytes = 0;
            state.generations.clear();
            state.outlines.clear();
            state.outline_bytes = 0;
        }
    }

    /// Returns how many inserts were rejected for exceeding the byte budget or the file ceiling.
    pub fn rejections(&self) -> u64 {
        self.state
            .lock()
            .map(|state| state.rejections)
            .unwrap_or_default()
    }
}

/// Estimated resident bytes of one parsed outline, from its symbol text plus a fixed
/// per-symbol overhead for the line numbers and struct fields.
fn outline_estimated_bytes(symbols: &[OutlineSymbol]) -> usize {
    symbols
        .iter()
        .map(|symbol| {
            32 + symbol.name.len()
                + symbol.kind.len()
                + symbol.container.as_ref().map_or(0, String::len)
        })
        .sum()
}

/// Resolves the [`SnapshotStamp`] of `repo_root` by asking git for `HEAD`.
///
/// Falls back to the root directory mtime when the path is not a git work tree, so callers always
/// get a deterministic invalidation key without shelling out twice.
pub fn snapshot_stamp(repo_root: &Path) -> Result<SnapshotStamp, BrokerError> {
    if let Some(sha) = crate::worktree::head_sha(repo_root)? {
        return Ok(SnapshotStamp::HeadSha(sha));
    }
    let metadata =
        std::fs::metadata(repo_root).map_err(|source| BrokerError::io(repo_root, source))?;
    let modified = metadata
        .modified()
        .map_err(|source| BrokerError::io(repo_root, source))?;
    let nanos = modified
        .duration_since(std::time::UNIX_EPOCH)
        .map(|dur| dur.as_nanos() as u64)
        .unwrap_or(0);
    Ok(SnapshotStamp::MtimeNanos(nanos))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const MIB: usize = 1024 * 1024;

    fn result_key(tool: &str, args: Value) -> CacheKey {
        CacheKey::new(
            Path::new("/repo"),
            SnapshotStamp::HeadSha("abc".to_string()),
            tool,
            &args,
        )
        .expect("cache key")
    }

    fn file_key(workspace: &str, path: &str) -> FileKey {
        FileKey::new(Path::new(workspace), Path::new(path))
    }

    fn stamp(mtime_nanos: u64, size_bytes: u64) -> FileStamp {
        FileStamp {
            mtime_nanos,
            size_bytes,
        }
    }

    fn text(lines: usize) -> Arc<str> {
        let body: String = (1..=lines)
            .map(|line| format!("line-{line:03}\n"))
            .collect();
        Arc::from(body)
    }

    #[test]
    fn one_whole_file_entry_serves_every_line_range() {
        let cache = ReadCache::new(1024);
        let key = file_key("/ws", "/ws/src/a.rs");
        let body = text(100);

        assert!(
            cache.insert_file(key.clone(), stamp(1, body.len() as u64), Arc::clone(&body)),
            "the whole file must be cached once"
        );
        let first = cache
            .file_text(&key, stamp(1, body.len() as u64))
            .expect("hit");
        let second = cache
            .file_text(&key, stamp(1, body.len() as u64))
            .expect("hit");
        assert_eq!(&*first, &*body);
        assert_eq!(&*second, &*body);
        assert_eq!(cache.hit_miss_counts(), (2, 0));
        assert_eq!(cache.status().entries, 1);
    }

    #[test]
    fn file_entries_are_revalidated_by_their_stamp() {
        let cache = ReadCache::new(1024);
        let key = file_key("/ws", "/ws/src/a.rs");
        assert!(cache.insert_file(key.clone(), stamp(1, 10), text(2)));

        assert!(
            cache.file_text(&key, stamp(2, 10)).is_none(),
            "a newer mtime must miss"
        );
        assert_eq!(cache.status().bytes, 0, "the stale entry must be dropped");
        assert!(
            cache.file_text(&key, stamp(2, 11)).is_none(),
            "a different size must miss as well"
        );
        assert_eq!(cache.hit_miss_counts(), (0, 2));
    }

    #[test]
    fn single_file_invalidation_keeps_other_files_warm() {
        let cache = ReadCache::new(4096);
        let patched = file_key("/ws", "/ws/src/patched.rs");
        let untouched = file_key("/ws", "/ws/src/untouched.rs");
        assert!(cache.insert_file(patched.clone(), stamp(1, 10), text(2)));
        assert!(cache.insert_file(untouched.clone(), stamp(1, 10), text(2)));

        assert_eq!(
            cache.invalidate_file(Path::new("/ws"), Path::new("/ws/src/patched.rs")),
            1
        );
        assert!(cache.file_text(&patched, stamp(1, 10)).is_none());
        assert!(
            cache.file_text(&untouched, stamp(1, 10)).is_some(),
            "unmodified files must stay cached"
        );
    }

    #[test]
    fn single_file_invalidation_retires_that_workspaces_query_results() {
        let cache = ReadCache::new(4096);
        let key = result_key("searchText", serde_json::json!({"query": "needle"}));
        assert!(cache.insert_result(key.clone(), CacheEntry::new("hit")));
        assert!(cache.get_result(&key).is_some());

        cache.invalidate_file(Path::new("/repo"), Path::new("/repo/src/a.rs"));
        assert!(
            cache.get_result(&key).is_none(),
            "a write must retire query results of that workspace"
        );
        assert!(cache.insert_result(key.clone(), CacheEntry::new("fresh")));
        assert!(cache.get_result(&key).is_some());
    }

    #[test]
    fn invalidations_stay_inside_the_worktree_that_changed() {
        let cache = ReadCache::new(4096);
        let mine = file_key("/wt1", "/wt1/src/a.rs");
        let theirs = file_key("/wt2", "/wt2/src/a.rs");
        assert!(cache.insert_file(mine.clone(), stamp(1, 10), text(2)));
        assert!(cache.insert_file(theirs.clone(), stamp(1, 10), text(2)));

        let mine_query = CacheKey::new(
            Path::new("/wt1"),
            SnapshotStamp::HeadSha("abc".to_string()),
            "listFiles",
            &serde_json::json!({"path": "src"}),
        )
        .expect("mine");
        let theirs_query = CacheKey::new(
            Path::new("/wt2"),
            SnapshotStamp::HeadSha("abc".to_string()),
            "listFiles",
            &serde_json::json!({"path": "src"}),
        )
        .expect("theirs");
        assert!(cache.insert_result(mine_query.clone(), CacheEntry::new("mine")));
        assert!(cache.insert_result(theirs_query.clone(), CacheEntry::new("theirs")));

        cache.invalidate_file(Path::new("/wt1"), Path::new("/wt1/src/a.rs"));
        cache.invalidate_search_results(Path::new("/wt1"));

        assert!(cache.file_text(&mine, stamp(1, 10)).is_none());
        assert!(
            cache.file_text(&theirs, stamp(1, 10)).is_some(),
            "other worktrees must stay warm"
        );
        assert!(cache.get_result(&mine_query).is_none());
        assert!(cache.get_result(&theirs_query).is_some());
    }

    #[test]
    fn distinct_snapshots_do_not_share_entries() {
        let cache = ReadCache::new(1024);
        let args = serde_json::json!({"query": "needle"});
        let a = CacheKey::new(
            Path::new("/repo"),
            SnapshotStamp::HeadSha("aaa".to_string()),
            "searchText",
            &args,
        )
        .expect("key a");
        let b = CacheKey::new(
            Path::new("/repo"),
            SnapshotStamp::MtimeNanos(42),
            "searchText",
            &args,
        )
        .expect("key b");

        assert!(cache.insert_result(a.clone(), CacheEntry::new("first")));
        assert!(cache.get_result(&b).is_none());
        assert!(cache.get_result(&a).is_some());
    }

    #[test]
    fn arguments_are_canonicalized_for_the_key() {
        let cache = ReadCache::new(1024);
        let a = result_key("searchText", serde_json::json!({"q": "x", "limit": 5}));
        let b = result_key("searchText", serde_json::json!({"limit": 5, "q": "x"}));
        assert_eq!(a, b);
        assert!(cache.insert_result(a, CacheEntry::new("hit")));
        assert!(cache.get_result(&b).is_some());
    }

    #[test]
    fn byte_budget_evicts_least_recently_used_entries() {
        let cache = ReadCache::with_entry_capacity(200, 16);
        let k1 = result_key("readFile", serde_json::json!({"path": "1"}));
        let k2 = result_key("readFile", serde_json::json!({"path": "2"}));

        assert!(cache.insert_result(k1.clone(), CacheEntry::new(vec![b'a'; 120])));
        assert!(cache.insert_result(k2.clone(), CacheEntry::new(vec![b'b'; 120])));

        assert!(
            cache.get_result(&k1).is_none(),
            "oldest entry must be evicted"
        );
        assert!(cache.get_result(&k2).is_some(), "newest entry must survive");
        let status = cache.status();
        assert_eq!(status.bytes, 120);
        assert_eq!(status.evictions, 1);
    }

    #[test]
    fn file_entries_and_query_results_share_one_budget() {
        let cache = ReadCache::with_entry_capacity(200, 16);
        let query = result_key("searchText", serde_json::json!({"query": "needle"}));
        let file = file_key("/ws", "/ws/src/a.rs");

        assert!(cache.insert_result(query.clone(), CacheEntry::new(vec![b'q'; 120])));
        assert!(cache.insert_file(file.clone(), stamp(1, 120), Arc::from("x".repeat(120))));

        assert!(
            cache.get_result(&query).is_none(),
            "the older query result must be evicted"
        );
        assert!(cache.file_text(&file, stamp(1, 120)).is_some());
        assert_eq!(cache.status().bytes, 120);
    }

    #[test]
    fn payload_larger_than_capacity_is_rejected_without_flushing() {
        let cache = ReadCache::new(200);
        let keep = result_key("readFile", serde_json::json!({"path": "keep"}));
        let huge = result_key("readFile", serde_json::json!({"path": "huge"}));

        assert!(cache.insert_result(keep.clone(), CacheEntry::new(vec![b'k'; 100])));
        assert!(!cache.insert_result(huge, CacheEntry::new(vec![b'h'; 201])));
        assert!(cache.get_result(&keep).is_some());
        assert_eq!(cache.rejections(), 1);
    }

    #[test]
    fn file_larger_than_the_per_file_ceiling_is_not_cached() {
        let cache = ReadCache::new(64 * MIB);
        let keep = file_key("/ws", "/ws/src/keep.rs");
        let huge = file_key("/ws", "/ws/src/huge.log");
        assert!(cache.insert_file(keep.clone(), stamp(1, 5), text(1)));

        let oversized: Arc<str> = Arc::from("x".repeat(MAX_CACHED_FILE_BYTES + 1));
        assert!(
            !cache.insert_file(huge, stamp(1, oversized.len() as u64), oversized),
            "one huge file must not evict the working set"
        );
        assert_eq!(cache.rejections(), 1);
        assert!(cache.file_text(&keep, stamp(1, 5)).is_some());
    }

    #[test]
    fn default_budget_matches_spec_ceiling() {
        let cache = ReadCache::new(crate::BROKER_READ_CACHE_MAX_BYTES);
        assert_eq!(cache.capacity_bytes(), 64 * MIB);
        let k = result_key("search_tools", serde_json::json!({"query": "git"}));
        assert!(cache.insert_result(k.clone(), CacheEntry::new(vec![b'z'; 64 * MIB])));
        assert!(cache.get_result(&k).is_some());
        assert_eq!(cache.status().bytes, 64 * MIB);
    }

    #[test]
    fn same_payload_overwrites_without_double_counting_bytes() {
        let cache = ReadCache::new(1024);
        let k = result_key("readFile", serde_json::json!({"path": "a"}));
        assert!(cache.insert_result(k.clone(), CacheEntry::new(vec![b'a'; 40])));
        assert!(cache.insert_result(k.clone(), CacheEntry::new(vec![b'a'; 10])));
        assert_eq!(cache.status().bytes, 10);
        assert_eq!(cache.status().entries, 1);
    }

    #[test]
    fn invalidate_workspace_drops_only_that_repositorys_entries() {
        let cache = ReadCache::new(4096);
        let mine = file_key("/repo", "/repo/a");
        let mine_query = result_key("listFiles", serde_json::json!({"path": "a"}));
        let theirs = file_key("/other", "/other/a");
        let theirs_query = CacheKey::new(
            Path::new("/other"),
            SnapshotStamp::HeadSha("abc".to_string()),
            "listFiles",
            &serde_json::json!({"path": "a"}),
        )
        .expect("other key");

        assert!(cache.insert_file(mine.clone(), stamp(1, 100), text(2)));
        assert!(cache.insert_result(mine_query.clone(), CacheEntry::new(vec![b'm'; 100])));
        assert!(cache.insert_file(theirs.clone(), stamp(1, 100), text(2)));
        assert!(cache.insert_result(theirs_query.clone(), CacheEntry::new(vec![b't'; 100])));

        assert_eq!(cache.invalidate_workspace(Path::new("/repo")), 2);
        assert!(cache.file_text(&mine, stamp(1, 100)).is_none());
        assert!(cache.get_result(&mine_query).is_none());
        assert!(cache.file_text(&theirs, stamp(1, 100)).is_some());
        assert!(cache.get_result(&theirs_query).is_some());
        assert_eq!(
            cache.status().bytes,
            100 + text(2).len(),
            "only the other worktree's entries may remain"
        );
    }

    #[test]
    fn clear_drops_entries_and_keeps_counters() {
        let cache = ReadCache::new(1024);
        let k = result_key("searchText", serde_json::json!({"query": "x"}));
        assert!(cache.insert_result(k.clone(), CacheEntry::new("hit")));
        assert!(cache.get_result(&k).is_some());

        cache.clear();
        assert!(cache.get_result(&k).is_none());
        assert_eq!(cache.status().entries, 0);
        assert_eq!(cache.status().bytes, 0);
        assert_eq!(cache.hit_miss_counts(), (1, 1));
    }

    #[test]
    fn snapshot_of_plain_directory_uses_mtime() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let stamp = snapshot_stamp(tmp.path()).expect("stamp");
        assert!(matches!(stamp, SnapshotStamp::MtimeNanos(_)));
    }

    fn outline_symbols(name: &str) -> Arc<Vec<OutlineSymbol>> {
        Arc::new(vec![OutlineSymbol {
            name: name.to_string(),
            kind: "function".to_string(),
            line: 1,
            end_line: 2,
            container: None,
        }])
    }

    #[test]
    fn outlines_are_served_only_for_the_matching_stamp() {
        let cache = ReadCache::new(4096);
        let key = file_key("/ws", "/ws/src/a.rs");
        cache.insert_outline(key.clone(), stamp(1, 10), outline_symbols("alpha"));

        assert!(cache.outline(&key, stamp(1, 10)).is_some());
        assert!(
            cache.outline(&key, stamp(2, 10)).is_none(),
            "a changed file must not replay the old outline"
        );
        // Outline lookups stay out of the LRU hit/miss counters.
        assert_eq!(cache.hit_miss_counts(), (0, 0));
    }

    #[test]
    fn outline_invalidation_follows_file_and_workspace_drops() {
        let cache = ReadCache::new(4096);
        let patched = file_key("/ws", "/ws/src/patched.rs");
        let untouched = file_key("/ws", "/ws/src/untouched.rs");
        let elsewhere = file_key("/other", "/other/src/patched.rs");
        cache.insert_outline(patched.clone(), stamp(1, 10), outline_symbols("a"));
        cache.insert_outline(untouched.clone(), stamp(1, 10), outline_symbols("b"));
        cache.insert_outline(elsewhere.clone(), stamp(1, 10), outline_symbols("c"));

        cache.invalidate_file(Path::new("/ws"), Path::new("/ws/src/patched.rs"));
        assert!(cache.outline(&patched, stamp(1, 10)).is_none());
        assert!(cache.outline(&untouched, stamp(1, 10)).is_some());

        cache.invalidate_workspace(Path::new("/ws"));
        assert!(cache.outline(&untouched, stamp(1, 10)).is_none());
        assert!(
            cache.outline(&elsewhere, stamp(1, 10)).is_some(),
            "another worktree's outline must stay warm"
        );

        cache.clear();
        assert!(cache.outline(&elsewhere, stamp(1, 10)).is_none());
    }
}
