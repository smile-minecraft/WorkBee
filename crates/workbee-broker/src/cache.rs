//! RAM-only read cache for read-only tool results.
//!
//! `.project-doc/workbee-v1-spec.md` §6.2 caps the cache at 64 MiB and requires the key
//! `(repo_root, head_sha_or_mtime, tool_name, canonical_args_hash)`. Nothing is ever written to
//! disk, so the cache cannot leak repository content into `data_dir`.

use std::num::NonZeroUsize;
use std::sync::Mutex;

use lru::LruCache;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::BrokerError;
use crate::protocol::{CacheStatus, canonical_args_hash};

/// Maximum number of resident entries regardless of payload sizes.
pub const DEFAULT_CACHE_ENTRIES: usize = 4096;

/// Validation stamp for a repository snapshot: the HEAD sha when known, else the mtime.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnapshotStamp {
    /// `git rev-parse HEAD` of the repository root when the path is a git work tree.
    HeadSha(String),
    /// Filesystem mtime of `repo_root` in nanoseconds since the Unix epoch.
    MtimeNanos(u64),
}

/// Cache key of one read-only tool result.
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
        repo_root: &std::path::Path,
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

#[derive(Debug)]
struct CacheState {
    entries: LruCache<CacheKey, CacheEntry>,
    bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
    rejections: u64,
}

impl CacheState {
    fn new(capacity_entries: usize) -> Self {
        let capacity = NonZeroUsize::new(capacity_entries.max(1)).expect("non-zero capacity");
        Self {
            entries: LruCache::new(capacity),
            bytes: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
            rejections: 0,
        }
    }
}

/// Size-bounded, RAM-only LRU cache for read-only tool results.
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

    /// Looks up `key`, recording a hit or miss.
    pub fn get(&self, key: &CacheKey) -> Option<CacheEntry> {
        let mut state = self.state.lock().ok()?;
        if let Some(entry) = state.entries.get(key) {
            let entry = entry.clone();
            state.hits += 1;
            return Some(entry);
        }
        state.misses += 1;
        None
    }

    /// Inserts `entry`, evicting LRU entries until the byte budget is respected.
    ///
    /// A payload larger than the whole budget is rejected instead of flushing the cache.
    pub fn insert(&self, key: CacheKey, entry: CacheEntry) -> bool {
        if entry.len() > self.capacity_bytes {
            if let Ok(mut state) = self.state.lock() {
                state.rejections += 1;
            }
            return false;
        }

        let Ok(mut state) = self.state.lock() else {
            return false;
        };

        let size = entry.len();
        if let Some(previous) = state.entries.pop(&key) {
            state.bytes = state.bytes.saturating_sub(previous.len());
        }
        while state.bytes.saturating_add(size) > self.capacity_bytes {
            let Some((_, evicted)) = state.entries.pop_lru() else {
                break;
            };
            state.bytes = state.bytes.saturating_sub(evicted.len());
            state.evictions += 1;
        }
        state.bytes = state.bytes.saturating_add(size);
        if state.entries.put(key, entry).is_some() {
            state.evictions += 1;
        }
        true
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
        }
    }

    /// Drops the entries cached for `repo_root` and returns how many were removed.
    ///
    /// A snapshot stamp only changes when `HEAD` or the root mtime moves, so a same-session write
    /// (`applyPatch`, a mutating `runPreset`) would otherwise keep serving pre-write bytes to
    /// `readFile`. Scoping the invalidation to one repository keeps other worktrees warm.
    pub fn invalidate_repo(&self, repo_root: &std::path::Path) -> usize {
        let key = repo_root.to_string_lossy().into_owned();
        let Ok(mut state) = self.state.lock() else {
            return 0;
        };
        let doomed: Vec<CacheKey> = state
            .entries
            .iter()
            .filter(|(entry_key, _)| entry_key.repo_root == key)
            .map(|(entry_key, _)| entry_key.clone())
            .collect();
        let mut removed = 0;
        for entry_key in doomed {
            if let Some(entry) = state.entries.pop(&entry_key) {
                state.bytes = state.bytes.saturating_sub(entry.len());
                removed += 1;
            }
        }
        removed
    }

    /// Returns how many inserts were rejected for exceeding the byte budget.
    pub fn rejections(&self) -> u64 {
        self.state
            .lock()
            .map(|state| state.rejections)
            .unwrap_or_default()
    }
}

/// Resolves the [`SnapshotStamp`] of `repo_root` by asking git for `HEAD`.
///
/// Falls back to the root directory mtime when the path is not a git work tree, so callers always
/// get a deterministic invalidation key without shelling out twice.
pub fn snapshot_stamp(repo_root: &std::path::Path) -> Result<SnapshotStamp, BrokerError> {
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

    fn key(tool: &str, args: Value) -> CacheKey {
        CacheKey::new(
            Path::new("/repo"),
            SnapshotStamp::HeadSha("abc".to_string()),
            tool,
            &args,
        )
        .expect("cache key")
    }

    #[test]
    fn get_records_hits_and_misses() {
        let cache = ReadCache::new(1024);
        let k = key("readFile", serde_json::json!({"path": "a.rs"}));

        assert!(cache.get(&k).is_none());
        assert!(cache.insert(k.clone(), CacheEntry::new("contents")));
        let hit = cache.get(&k).expect("hit");
        assert_eq!(hit.payload, b"contents".to_vec());
        assert_eq!(cache.hit_miss_counts(), (1, 1));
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

        assert!(cache.insert(a.clone(), CacheEntry::new("first")));
        assert!(cache.get(&b).is_none());
        assert!(cache.get(&a).is_some());
    }

    #[test]
    fn invalidate_repo_drops_only_that_repositorys_entries() {
        let cache = ReadCache::new(4096);
        let mine = key("readFile", serde_json::json!({"path": "a"}));
        let theirs = CacheKey::new(
            Path::new("/other"),
            SnapshotStamp::HeadSha("abc".to_string()),
            "readFile",
            &serde_json::json!({"path": "a"}),
        )
        .expect("other key");

        assert!(cache.insert(mine.clone(), CacheEntry::new(vec![b'm'; 100])));
        assert!(cache.insert(theirs.clone(), CacheEntry::new(vec![b't'; 100])));

        assert_eq!(cache.invalidate_repo(Path::new("/repo")), 1);
        assert!(cache.get(&mine).is_none(), "same-repo entries must drop");
        assert!(cache.get(&theirs).is_some(), "other repos stay warm");
        assert_eq!(cache.status().bytes, 100);
    }

    #[test]
    fn arguments_are_canonicalized_for_the_key() {
        let cache = ReadCache::new(1024);
        let a = key("searchText", serde_json::json!({"q": "x", "limit": 5}));
        let b = key("searchText", serde_json::json!({"limit": 5, "q": "x"}));
        assert_eq!(a, b);
        assert!(cache.insert(a, CacheEntry::new("hit")));
        assert!(cache.get(&b).is_some());
    }

    #[test]
    fn byte_budget_evicts_least_recently_used_entries() {
        let cache = ReadCache::with_entry_capacity(200, 16);
        let k1 = key("readFile", serde_json::json!({"path": "1"}));
        let k2 = key("readFile", serde_json::json!({"path": "2"}));

        assert!(cache.insert(k1.clone(), CacheEntry::new(vec![b'a'; 120])));
        assert!(cache.insert(k2.clone(), CacheEntry::new(vec![b'b'; 120])));

        assert!(cache.get(&k1).is_none(), "oldest entry must be evicted");
        assert!(cache.get(&k2).is_some(), "newest entry must survive");
        let status = cache.status();
        assert_eq!(status.bytes, 120);
        assert_eq!(status.evictions, 1);
    }

    #[test]
    fn payload_larger_than_capacity_is_rejected_without_flushing() {
        let cache = ReadCache::new(200);
        let keep = key("readFile", serde_json::json!({"path": "keep"}));
        let huge = key("readFile", serde_json::json!({"path": "huge"}));

        assert!(cache.insert(keep.clone(), CacheEntry::new(vec![b'k'; 100])));
        assert!(!cache.insert(huge, CacheEntry::new(vec![b'h'; 201])));
        assert!(cache.get(&keep).is_some());
        assert_eq!(cache.rejections(), 1);
    }

    #[test]
    fn default_budget_matches_spec_ceiling() {
        let cache = ReadCache::new(crate::BROKER_READ_CACHE_MAX_BYTES);
        assert_eq!(cache.capacity_bytes(), 64 * MIB);
        let k = key("search_tools", serde_json::json!({"query": "git"}));
        assert!(cache.insert(k.clone(), CacheEntry::new(vec![b'z'; 64 * MIB])));
        assert!(cache.get(&k).is_some());
        assert_eq!(cache.status().bytes, 64 * MIB);
    }

    #[test]
    fn same_payload_overwrites_without_double_counting_bytes() {
        let cache = ReadCache::new(1024);
        let k = key("readFile", serde_json::json!({"path": "a"}));
        assert!(cache.insert(k.clone(), CacheEntry::new(vec![b'a'; 40])));
        assert!(cache.insert(k.clone(), CacheEntry::new(vec![b'a'; 10])));
        assert_eq!(cache.status().bytes, 10);
        assert_eq!(cache.status().entries, 1);
    }

    #[test]
    fn snapshot_of_plain_directory_uses_mtime() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let stamp = snapshot_stamp(tmp.path()).expect("stamp");
        assert!(matches!(stamp, SnapshotStamp::MtimeNanos(_)));
    }
}
