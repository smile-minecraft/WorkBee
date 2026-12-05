//! Weak-model runtime guardrails: [`LoopBreaker`] and [`NoOpGuard`].
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §4.3:
//! - `LoopBreaker`: normalizes error output, computes `blake3`, and trips `StopReason::LoopBreaker`
//!   after 3 consecutive identical error fingerprints.
//! - `NoOpGuard`: blocks the 2nd consecutive identical `(tool_name, canonical_args)` call without
//!   re-running the underlying tool.

use serde_json::Value;

use crate::StopReason;
use crate::prompt::{canonicalize_json, format_blake3_hash};

/// Default consecutive identical error count that trips [`LoopBreaker`].
pub const DEFAULT_LOOP_BREAKER_THRESHOLD: u32 = 3;

/// Default consecutive identical tool call count blocked by [`NoOpGuard`].
pub const DEFAULT_NOOP_THRESHOLD: u32 = 2;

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

/// Outcome returned by [`NoOpGuard::check_call`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoOpDecision {
    /// Call is permitted to execute.
    Allow,
    /// Identical call repeated consecutively; do not execute underlying tool.
    Blocked { hint: String, repeat_count: u32 },
}

/// Blocks repeated identical tool calls with identical canonicalized arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoOpGuard {
    threshold: u32,
    last_call_hash: Option<String>,
    consecutive_count: u32,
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
        }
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

    /// Resets tracked call history.
    pub fn reset(&mut self) {
        self.last_call_hash = None;
        self.consecutive_count = 0;
    }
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
}
