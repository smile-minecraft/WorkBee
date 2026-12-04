//! Thread-safe Code Mode telemetry counters mapped directly to `workbee_core::CodeModeMetrics`.

use std::sync::atomic::{AtomicU32, Ordering};

use workbee_core::CodeModeMetrics;

/// Accumulator for `RunTelemetry.codeMode` counters.
///
/// Safe to share across async tasks via `Arc<CodeModeMetricsCollector>`.
#[derive(Debug, Default)]
pub struct CodeModeMetricsCollector {
    search_calls: AtomicU32,
    exec_calls: AtomicU32,
    preflight_rejects: AtomicU32,
    sandbox_oom_kills: AtomicU32,
    sandbox_timeouts: AtomicU32,
    host_calls_total: AtomicU32,
    output_spill_count: AtomicU32,
}

impl CodeModeMetricsCollector {
    /// Creates a zero-initialized collector.
    pub fn new() -> Self {
        Self::default()
    }

    /// Increments `searchCalls`.
    pub fn record_search_call(&self) {
        self.search_calls.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments `execCalls`.
    pub fn record_exec_call(&self) {
        self.exec_calls.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments `preflightRejects`.
    pub fn record_preflight_reject(&self) {
        self.preflight_rejects.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments `sandboxOomKills`.
    pub fn record_oom_kill(&self) {
        self.sandbox_oom_kills.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments `sandboxTimeouts`.
    pub fn record_timeout(&self) {
        self.sandbox_timeouts.fetch_add(1, Ordering::Relaxed);
    }

    /// Adds `delta` to `hostCallsTotal`.
    pub fn record_host_calls(&self, delta: u32) {
        self.host_calls_total.fetch_add(delta, Ordering::Relaxed);
    }

    /// Increments `outputSpillCount`.
    pub fn record_output_spill(&self) {
        self.output_spill_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Takes a consistent snapshot as [`workbee_core::CodeModeMetrics`].
    pub fn snapshot(&self) -> CodeModeMetrics {
        CodeModeMetrics {
            search_calls: self.search_calls.load(Ordering::Relaxed),
            exec_calls: self.exec_calls.load(Ordering::Relaxed),
            preflight_rejects: self.preflight_rejects.load(Ordering::Relaxed),
            sandbox_oom_kills: self.sandbox_oom_kills.load(Ordering::Relaxed),
            sandbox_timeouts: self.sandbox_timeouts.load(Ordering::Relaxed),
            host_calls_total: self.host_calls_total.load(Ordering::Relaxed),
            output_spill_count: self.output_spill_count.load(Ordering::Relaxed),
        }
    }

    /// Accumulates current counters into an existing [`CodeModeMetrics`] struct.
    pub fn add_into(&self, target: &mut CodeModeMetrics) {
        let snap = self.snapshot();
        target.search_calls = target.search_calls.saturating_add(snap.search_calls);
        target.exec_calls = target.exec_calls.saturating_add(snap.exec_calls);
        target.preflight_rejects = target
            .preflight_rejects
            .saturating_add(snap.preflight_rejects);
        target.sandbox_oom_kills = target
            .sandbox_oom_kills
            .saturating_add(snap.sandbox_oom_kills);
        target.sandbox_timeouts = target
            .sandbox_timeouts
            .saturating_add(snap.sandbox_timeouts);
        target.host_calls_total = target
            .host_calls_total
            .saturating_add(snap.host_calls_total);
        target.output_spill_count = target
            .output_spill_count
            .saturating_add(snap.output_spill_count);
    }
}
