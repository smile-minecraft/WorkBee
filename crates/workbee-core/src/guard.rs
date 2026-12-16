//! Weak-model runtime guardrails: [`LoopBreaker`] and [`NoOpGuard`].
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §4.3:
//! - `LoopBreaker`: normalizes error output, computes `blake3`, and trips `StopReason::LoopBreaker`
//!   after 3 consecutive identical error fingerprints.
//! - `NoOpGuard`: blocks the 2nd consecutive identical `(tool_name, canonical_args)` call without
//!   re-running the underlying tool, and detects cross-turn repeated exploration (re-reading a
//!   highly overlapping line range or repeating a query) so a weak model is first nudged to
//!   change direction and only blocked when it keeps looping.

use std::collections::VecDeque;

use serde_json::Value;

use crate::StopReason;
use crate::prompt::{canonicalize_json, format_blake3_hash};

/// Default consecutive identical error count that trips [`LoopBreaker`].
pub const DEFAULT_LOOP_BREAKER_THRESHOLD: u32 = 3;

/// Default consecutive identical tool call count blocked by [`NoOpGuard`].
pub const DEFAULT_NOOP_THRESHOLD: u32 = 2;

/// Repeated overlapping explorations of one target before [`NoOpGuard`] attaches a hint.
pub const DEFAULT_EXPLORATION_HINT_THRESHOLD: u32 = 2;

/// Repeated overlapping explorations of one target before [`NoOpGuard`] blocks the call.
pub const DEFAULT_EXPLORATION_BLOCK_THRESHOLD: u32 = 4;

/// How many distinct exploration targets the cross-turn history remembers.
pub const DEFAULT_EXPLORATION_HISTORY: usize = 32;

/// Minimum overlap, as a percentage of the newly requested range, counted as a repeat.
pub const EXPLORATION_OVERLAP_PERCENT: u32 = 80;

/// Line range standing for "the whole file", so a range read after a whole-file read still
/// counts as fully covered.
pub const WHOLE_FILE_RANGE: (usize, usize) = (1, usize::MAX);

/// Normalizes an error string so volatile elements (ANSI color codes, CRLF, whitespace variance,
/// hex addresses, and ISO timestamps) do not defeat error fingerprinting.
pub fn normalize_error(raw: &str) -> String {
    let stripped = strip_ansi_codes(raw);
    let mut lines = Vec::new();
    for line in stripped.replace("\r\n", "\n").lines() {
        let collapsed: Vec<String> = line
            .split_whitespace()
            .map(normalize_volatile_token)
            .collect();
        if !collapsed.is_empty() {
            lines.push(collapsed.join(" "));
        }
    }
    lines.join("\n")
}

/// Computes the canonical `blake3:<64-char-lowercase-hex>` fingerprint of a normalized error.
pub fn error_fingerprint(raw: &str) -> String {
    let normalized = normalize_error(raw);
    format_blake3_hash(normalized.as_bytes())
}

fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn normalize_volatile_token(token: &str) -> String {
    let is_punct = |c: char| matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ':' | ',' | ';');
    let trimmed = token.trim_matches(is_punct);
    let prefix_len = token.find(trimmed).unwrap_or(0);
    let prefix = &token[..prefix_len];
    let suffix = &token[prefix_len + trimmed.len()..];

    // Normalize ISO-8601 UTC timestamps like 2026-12-05T05:00:00Z
    if trimmed.len() >= 20
        && trimmed.as_bytes().get(4) == Some(&b'-')
        && trimmed.as_bytes().get(7) == Some(&b'-')
        && trimmed.as_bytes().get(10) == Some(&b'T')
    {
        return format!("{prefix}<TS>{suffix}");
    }
    // Normalize hex memory addresses like 0x7fff1234abcd
    if let Some(hex) = trimmed.strip_prefix("0x")
        && hex.len() >= 4
        && hex.chars().all(|c| c.is_ascii_hexdigit())
    {
        return format!("{prefix}<HEX>{suffix}");
    }
    token.to_string()
}

/// Outcome returned by [`LoopBreaker::record_error`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopBreakerDecision {
    /// Below threshold; execution may continue.
    Continue { fingerprint: String, count: u32 },
    /// Threshold reached; abort session with [`StopReason::LoopBreaker`].
    Trip {
        fingerprint: String,
        count: u32,
        stop_reason: StopReason,
    },
}

/// Consecutive identical error fingerprint circuit breaker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopBreaker {
    threshold: u32,
    last_fingerprint: Option<String>,
    consecutive_count: u32,
    trips: u32,
}

impl Default for LoopBreaker {
    fn default() -> Self {
        Self::new(DEFAULT_LOOP_BREAKER_THRESHOLD)
    }
}

impl LoopBreaker {
    /// Creates a new [`LoopBreaker`] tripping after `threshold` consecutive identical errors
    /// (minimum 1).
    pub fn new(threshold: u32) -> Self {
        Self {
            threshold: threshold.max(1),
            last_fingerprint: None,
            consecutive_count: 0,
            trips: 0,
        }
    }

    /// Records a tool/execution error output and evaluates whether the breaker trips.
    pub fn record_error(&mut self, error_output: &str) -> LoopBreakerDecision {
        let fingerprint = error_fingerprint(error_output);
        if self.last_fingerprint.as_deref() == Some(fingerprint.as_str()) {
            self.consecutive_count = self.consecutive_count.saturating_add(1);
        } else {
            self.last_fingerprint = Some(fingerprint.clone());
            self.consecutive_count = 1;
        }

        if self.consecutive_count >= self.threshold {
            self.trips = self.trips.saturating_add(1);
            LoopBreakerDecision::Trip {
                fingerprint,
                count: self.consecutive_count,
                stop_reason: StopReason::LoopBreaker,
            }
        } else {
            LoopBreakerDecision::Continue {
                fingerprint,
                count: self.consecutive_count,
            }
        }
    }

    /// Resets the consecutive error streak after a successful step.
    pub fn record_success(&mut self) {
        self.last_fingerprint = None;
        self.consecutive_count = 0;
    }

    /// Returns total number of times this breaker has tripped (`guardrails.loopBreakerTrips`).
    pub fn trips(&self) -> u32 {
        self.trips
    }
}

/// Outcome returned by [`NoOpGuard::check_call`] and [`NoOpGuard::check_exploration`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoOpDecision {
    /// Call is permitted to execute.
    Allow,
    /// The call mostly repeats earlier exploration; it may run, but the model should be steered
    /// to a different range, file, or approach.
    Hint { hint: String, repeat_count: u32 },
    /// Identical call repeated consecutively or exploration repeated too often; do not execute
    /// the underlying tool.
    Blocked { hint: String, repeat_count: u32 },
}

/// One remembered exploration target of the cross-turn history.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExplorationRecord {
    /// Stable identity of what was explored (tool plus path, query, or preset).
    target: String,
    /// Lines this target has covered so far, merged across every call that hit it.
    coverage: ExploredCoverage,
    /// How many calls in a row repeated this target without adding new lines, counting the
    /// call that started the record.
    repeats: u32,
}

/// What the calls of one exploration target have covered so far.
///
/// Range reads remember the exact 1-based inclusive lines they returned, so two disjoint
/// segments of one file add up instead of being mistaken for a re-read of each other.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ExploredCoverage {
    /// A target without a line dimension (search query, git view, preset): calls match on
    /// identity alone.
    Whole,
    /// Merged, disjoint, ascending 1-based inclusive line intervals that were read.
    Lines(Vec<(usize, usize)>),
}

impl ExploredCoverage {
    /// Coverage of a first call: identity only, or exactly the lines it returned.
    fn of(range: Option<(usize, usize)>) -> Self {
        match range {
            Some((start, end)) => Self::Lines(vec![normalize_range(start, end)]),
            None => Self::Whole,
        }
    }

    /// Percentage of `range` already covered here.
    fn coverage_percent(&self, range: Option<(usize, usize)>) -> u32 {
        match (self, range) {
            (Self::Whole, None) => 100,
            (Self::Lines(lines), Some((start, end))) => {
                covered_percent(lines, normalize_range(start, end))
            }
            // A target without lines never stands in for line coverage, and a call that
            // returned no lines (an empty file, a start past the end) repeats nothing.
            _ => 0,
        }
    }

    /// Folds one call into what this target covers.
    fn absorb(&mut self, range: Option<(usize, usize)>) {
        let Some(new) = range.map(|(start, end)| normalize_range(start, end)) else {
            // A call that returned no lines adds no line coverage.
            return;
        };
        match self {
            Self::Lines(lines) => merge_interval(lines, new),
            Self::Whole => *self = Self::Lines(vec![new]),
        }
    }
}

/// Blocks repeated identical tool calls and steers away from repeated exploration.
///
/// Exact duplicates are caught per consecutive call ([`Self::check_call`]); overlapping re-reads
/// are caught across turns ([`Self::check_exploration`]) with a bounded history that a mutation
/// clears.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoOpGuard {
    threshold: u32,
    last_call_hash: Option<String>,
    consecutive_count: u32,
    hint_threshold: u32,
    block_threshold: u32,
    history_capacity: usize,
    exploration: VecDeque<ExplorationRecord>,
}

impl Default for NoOpGuard {
    fn default() -> Self {
        Self::new(DEFAULT_NOOP_THRESHOLD)
    }
}

impl NoOpGuard {
    /// Creates a new [`NoOpGuard`] blocking on the `threshold`-th consecutive identical call
    /// (minimum 2).
    pub fn new(threshold: u32) -> Self {
        Self {
            threshold: threshold.max(2),
            last_call_hash: None,
            consecutive_count: 0,
            hint_threshold: DEFAULT_EXPLORATION_HINT_THRESHOLD,
            block_threshold: DEFAULT_EXPLORATION_BLOCK_THRESHOLD,
            history_capacity: DEFAULT_EXPLORATION_HISTORY,
            exploration: VecDeque::new(),
        }
    }

    /// Overrides the exploration hint/block thresholds and history capacity (both thresholds
    /// are clamped to at least 1 and the block threshold at least the hint threshold).
    pub fn with_exploration_limits(
        mut self,
        hint_threshold: u32,
        block_threshold: u32,
        history_capacity: usize,
    ) -> Self {
        self.hint_threshold = hint_threshold.max(1);
        self.block_threshold = block_threshold.max(self.hint_threshold);
        self.history_capacity = history_capacity.max(1);
        self
    }

    /// Evaluates whether `(tool_name, args)` is a consecutive duplicate call.
    pub fn check_call(&mut self, tool_name: &str, args: &Value) -> NoOpDecision {
        let canonical_args = canonicalize_json(args).unwrap_or_else(|_| args.to_string());
        let key = format!("{tool_name}\0{canonical_args}");
        let call_hash = format_blake3_hash(key.as_bytes());

        if self.last_call_hash.as_deref() == Some(call_hash.as_str()) {
            self.consecutive_count = self.consecutive_count.saturating_add(1);
        } else {
            self.last_call_hash = Some(call_hash);
            self.consecutive_count = 1;
        }

        if self.consecutive_count >= self.threshold {
            NoOpDecision::Blocked {
                hint: format!(
                    "Duplicate call to '{tool_name}' with identical arguments was blocked; adjust parameters or proceed with the previous output."
                ),
                repeat_count: self.consecutive_count,
            }
        } else {
            NoOpDecision::Allow
        }
    }

    /// Records one read-only host call and decides whether it repeats recent exploration.
    ///
    /// `target` identifies what was explored (tool plus path, query, or preset) and `range` is the
    /// 1-based inclusive line interval the call actually returned ([`WHOLE_FILE_RANGE`] for a whole
    /// file, `None` for a target without lines or a call that returned none). A call whose range is
    /// at least [`EXPLORATION_OVERLAP_PERCENT`] percent covered by the lines already explored for
    /// that target counts as a repeat: the second repeat in a row earns a [`NoOpDecision::Hint`] and
    /// [`Self::block_threshold`] of them block it. Lines that are still unexplored, another file, or
    /// the same target after [`Self::record_mutation`] are never treated as repeats.
    pub fn check_exploration(
        &mut self,
        target: &str,
        range: Option<(usize, usize)>,
    ) -> NoOpDecision {
        let matched = self.exploration.iter().position(|record| {
            record.target == target
                && record.coverage.coverage_percent(range) >= EXPLORATION_OVERLAP_PERCENT
        });

        let Some(index) = matched else {
            // New information: grow what this target covers and restart the repeat streak.
            match self
                .exploration
                .iter_mut()
                .find(|record| record.target == target)
            {
                Some(record) => {
                    record.coverage.absorb(range);
                    record.repeats = 1;
                }
                None => {
                    self.exploration.push_back(ExplorationRecord {
                        target: target.to_string(),
                        coverage: ExploredCoverage::of(range),
                        repeats: 1,
                    });
                    while self.exploration.len() > self.history_capacity {
                        self.exploration.pop_front();
                    }
                }
            }
            return NoOpDecision::Allow;
        };

        let record = &mut self.exploration[index];
        record.repeats = record.repeats.saturating_add(1);
        record.coverage.absorb(range);
        let repeats = record.repeats;
        if repeats >= self.block_threshold {
            // Deliberately count-free: an identical repeated block keeps one error fingerprint,
            // so the LoopBreaker can stop a model that ignores it.
            NoOpDecision::Blocked {
                hint: format!(
                    "Repeated exploration of '{target}' with no new information was blocked; move on to a different range, file, or approach."
                ),
                repeat_count: repeats,
            }
        } else if repeats >= self.hint_threshold {
            NoOpDecision::Hint {
                hint: format!(
                    "This call explores '{target}' again with a mostly overlapping range ({repeats} times); read a different range or file, or act on what you already have."
                ),
                repeat_count: repeats,
            }
        } else {
            NoOpDecision::Allow
        }
    }

    /// Forgets exploration history after the workspace changed (a write or a mutating command),
    /// so verifying a fresh edit is never mistaken for a repeated read.
    pub fn record_mutation(&mut self) {
        self.exploration.clear();
    }

    /// Resets tracked call history.
    pub fn reset(&mut self) {
        self.last_call_hash = None;
        self.consecutive_count = 0;
        self.exploration.clear();
    }
}

/// Clamps a requested 1-based inclusive range into the shape the overlap math expects.
fn normalize_range(start: usize, end: usize) -> (usize, usize) {
    let start = start.max(1);
    (start, end.max(start))
}

/// Percentage of `new` covered by `explored`, whose intervals are merged and disjoint.
fn covered_percent(explored: &[(usize, usize)], new: (usize, usize)) -> u32 {
    let covered: u128 = explored
        .iter()
        .map(|&(start, end)| {
            let overlap_start = start.max(new.0);
            let overlap_end = end.min(new.1);
            if overlap_start > overlap_end {
                0u128
            } else {
                (overlap_end - overlap_start) as u128 + 1
            }
        })
        .sum();
    let new_len = (new.1 - new.0) as u128 + 1;
    ((covered.min(new_len) * 100) / new_len) as u32
}

/// Adds one interval to merged, disjoint, ascending intervals.
fn merge_interval(intervals: &mut Vec<(usize, usize)>, new: (usize, usize)) {
    intervals.push(new);
    intervals.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(intervals.len());
    for (start, end) in intervals.drain(..) {
        match merged.last_mut() {
            // Overlapping and adjacent intervals describe one continuous block of read lines.
            Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    *intervals = merged;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_breaker_trips_on_third_normalized_identical_error() {
        let mut lb = LoopBreaker::default();

        let err1 = "\x1b[31merror[E0425]\x1b[0m at 2026-12-05T05:00:01Z: cannot find value `x` (0x7fff0001)";
        let err2 =
            "error[E0425]   at   2026-12-05T05:00:09Z:   cannot find value `x` (0x7fff9999)\r\n";
        let err3 = "error[E0425] at 2026-12-05T05:01:00Z: cannot find value `x` (0x0000abcd)";

        assert!(matches!(
            lb.record_error(err1),
            LoopBreakerDecision::Continue { count: 1, .. }
        ));
        assert!(matches!(
            lb.record_error(err2),
            LoopBreakerDecision::Continue { count: 2, .. }
        ));
        assert!(matches!(
            lb.record_error(err3),
            LoopBreakerDecision::Trip {
                count: 3,
                stop_reason: StopReason::LoopBreaker,
                ..
            }
        ));
        assert_eq!(lb.trips(), 1);

        // Success resets streak.
        lb.record_success();
        assert!(matches!(
            lb.record_error(err1),
            LoopBreakerDecision::Continue { count: 1, .. }
        ));
    }

    #[test]
    fn noop_guard_blocks_second_consecutive_identical_call_regardless_of_key_order() {
        let mut guard = NoOpGuard::default();

        let args_a = serde_json::json!({ "b": 2, "a": 1 });
        let args_b = serde_json::json!({ "a": 1, "b": 2 });
        let args_c = serde_json::json!({ "a": 1, "b": 3 });

        assert_eq!(
            guard.check_call("search_tools", &args_a),
            NoOpDecision::Allow
        );
        assert!(matches!(
            guard.check_call("search_tools", &args_b),
            NoOpDecision::Blocked {
                repeat_count: 2,
                ..
            }
        ));
        assert_eq!(
            guard.check_call("search_tools", &args_c),
            NoOpDecision::Allow
        );
    }

    #[test]
    fn exploration_guard_hints_then_blocks_overlapping_rereads() {
        let mut guard = NoOpGuard::default();
        let target = "readFile:src/lib.rs";

        assert_eq!(
            guard.check_exploration(target, Some((1, 40))),
            NoOpDecision::Allow
        );
        assert!(matches!(
            guard.check_exploration(target, Some((1, 45))),
            NoOpDecision::Hint {
                repeat_count: 2,
                ..
            }
        ));
        assert!(matches!(
            guard.check_exploration(target, Some((1, 50))),
            NoOpDecision::Hint {
                repeat_count: 3,
                ..
            }
        ));
        assert!(matches!(
            guard.check_exploration(target, Some((1, 55))),
            NoOpDecision::Blocked {
                repeat_count: 4,
                ..
            }
        ));
    }

    #[test]
    fn exploration_guard_allows_progressive_reads_and_new_targets() {
        let mut guard = NoOpGuard::default();

        assert_eq!(
            guard.check_exploration("readFile:src/a.rs", Some((1, 100))),
            NoOpDecision::Allow
        );
        assert_eq!(
            guard.check_exploration("readFile:src/a.rs", Some((101, 200))),
            NoOpDecision::Allow
        );
        assert_eq!(
            guard.check_exploration("readFile:src/a.rs", Some((201, 300))),
            NoOpDecision::Allow
        );
        // A different file is independent of the first one's history.
        assert_eq!(
            guard.check_exploration("readFile:src/b.rs", Some((1, 100))),
            NoOpDecision::Allow
        );
        // A partially overlapping read that mostly adds new lines stays allowed.
        assert_eq!(
            guard.check_exploration("readFile:src/a.rs", Some((250, 400))),
            NoOpDecision::Allow
        );
    }

    #[test]
    fn exploration_guard_treats_whole_file_reads_as_full_coverage() {
        let mut guard = NoOpGuard::default();
        assert_eq!(
            guard.check_exploration("readFile:src/a.rs", Some(WHOLE_FILE_RANGE)),
            NoOpDecision::Allow
        );
        assert!(matches!(
            guard.check_exploration("readFile:src/a.rs", Some((10, 20))),
            NoOpDecision::Hint { .. }
        ));
    }

    #[test]
    fn exploration_guard_repeats_exact_queries_across_turns() {
        let mut guard = NoOpGuard::default();
        let target = "searchText:needle|src|";

        assert_eq!(guard.check_exploration(target, None), NoOpDecision::Allow);
        assert!(matches!(
            guard.check_exploration(target, None),
            NoOpDecision::Hint {
                repeat_count: 2,
                ..
            }
        ));
        assert!(matches!(
            guard.check_exploration("searchText:other|src|", None),
            NoOpDecision::Allow
        ));
    }

    #[test]
    fn exploration_guard_forgets_history_after_a_mutation() {
        let mut guard = NoOpGuard::default();
        let target = "readFile:src/lib.rs";

        assert_eq!(
            guard.check_exploration(target, Some((1, 40))),
            NoOpDecision::Allow
        );
        assert!(matches!(
            guard.check_exploration(target, Some((1, 40))),
            NoOpDecision::Hint { .. }
        ));

        guard.record_mutation();
        assert_eq!(
            guard.check_exploration(target, Some((1, 40))),
            NoOpDecision::Allow,
            "re-reading a file after a write must not be treated as a loop"
        );
    }

    #[test]
    fn exploration_guard_history_is_bounded() {
        let mut guard = NoOpGuard::default().with_exploration_limits(2, 4, 2);

        assert_eq!(
            guard.check_exploration("readFile:src/a.rs", Some((1, 10))),
            NoOpDecision::Allow
        );
        assert_eq!(
            guard.check_exploration("readFile:src/b.rs", Some((1, 10))),
            NoOpDecision::Allow
        );
        assert_eq!(
            guard.check_exploration("readFile:src/c.rs", Some((1, 10))),
            NoOpDecision::Allow
        );
        // The oldest record (a.rs) fell out of the 2-entry history window.
        assert_eq!(
            guard.check_exploration("readFile:src/a.rs", Some((1, 10))),
            NoOpDecision::Allow
        );
    }

    #[test]
    fn exploration_guard_allows_paged_spill_reads_but_blocks_a_repeated_page() {
        let mut guard = NoOpGuard::default();
        let target = "readSpill:0001-exec.txt";

        // Paging forward through one spill returns new lines every single time.
        assert_eq!(
            guard.check_exploration(target, Some((1, 400))),
            NoOpDecision::Allow
        );
        assert_eq!(
            guard.check_exploration(target, Some((401, 800))),
            NoOpDecision::Allow
        );
        assert_eq!(
            guard.check_exploration(target, Some((801, 1200))),
            NoOpDecision::Allow
        );

        // A page that was already returned is a repeat, and repeating it blocks.
        assert!(matches!(
            guard.check_exploration(target, Some((401, 800))),
            NoOpDecision::Hint {
                repeat_count: 2,
                ..
            }
        ));
        assert!(matches!(
            guard.check_exploration(target, Some((401, 800))),
            NoOpDecision::Hint {
                repeat_count: 3,
                ..
            }
        ));
        assert!(matches!(
            guard.check_exploration(target, Some((401, 800))),
            NoOpDecision::Blocked {
                repeat_count: 4,
                ..
            }
        ));
    }

    #[test]
    fn exploration_guard_unions_segmented_reads_before_calling_one_a_repeat() {
        let mut guard = NoOpGuard::default();
        let target = "readFile:src/big.rs";

        assert_eq!(
            guard.check_exploration(target, Some((1, 100))),
            NoOpDecision::Allow
        );
        assert_eq!(
            guard.check_exploration(target, Some((101, 200))),
            NoOpDecision::Allow
        );
        // Both segments were returned, so asking for their union back is a repeat even
        // though no single earlier call covered all of it.
        assert!(matches!(
            guard.check_exploration(target, Some((1, 200))),
            NoOpDecision::Hint {
                repeat_count: 2,
                ..
            }
        ));
        // Overlap alone is not a repeat: most of this range was never read.
        assert_eq!(
            guard.check_exploration(target, Some((190, 300))),
            NoOpDecision::Allow
        );
    }

    #[test]
    fn exploration_guard_never_credits_a_call_that_returned_no_lines() {
        let mut guard = NoOpGuard::default();

        assert_eq!(
            guard.check_exploration("readFile:src/empty.rs", Some((1, 40))),
            NoOpDecision::Allow
        );
        // A read past the end of the file returns no lines, so it repeats nothing...
        assert_eq!(
            guard.check_exploration("readFile:src/empty.rs", None),
            NoOpDecision::Allow
        );
        // ...and it must not make the next read of real lines look like a repeat.
        assert_eq!(
            guard.check_exploration("readFile:src/empty.rs", Some((41, 80))),
            NoOpDecision::Allow
        );
        // A target without a line dimension still reports its own repeats.
        assert_eq!(
            guard.check_exploration("searchText:needle|src|", None),
            NoOpDecision::Allow
        );
        assert!(matches!(
            guard.check_exploration("searchText:needle|src|", None),
            NoOpDecision::Hint {
                repeat_count: 2,
                ..
            }
        ));
    }
}
