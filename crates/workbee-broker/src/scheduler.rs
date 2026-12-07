//! Dual-layer concurrency scheduling (I/O vs. local exec) and the RAM pressure gate.
//!
//! `.project-doc/workbee-v1-spec.md` §7 splits remote LLM/MCP I/O from local heavy execution so a swarm of
//! workers can never starve the host: two independent semaphores bound each layer, and a periodic
//! `sysinfo` memory check withholds exec permits when free RAM drops below
//! `limits.min_free_ram_ratio`.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio_util::sync::CancellationToken;

use crate::error::BrokerError;
use crate::llm::aimd::{AimdBucketStatus, AimdBuckets, AimdConfig};
use crate::protocol::PoolStatus;

/// Default cadence of the background RAM monitor (`.project-doc/workbee-v1-spec.md` §7).
pub const DEFAULT_RAM_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// Injectable host memory reader so tests never depend on the real machine's RAM.
pub trait MemoryProbe: fmt::Debug + Send + Sync {
    /// Returns `available / total` RAM as a ratio in `0.0..=1.0`, or `None` when unusable.
    fn free_ratio(&self) -> Option<f64>;
}

/// Real host memory probe backed by `sysinfo`.
#[derive(Debug)]
pub struct SysinfoProbe {
    system: Mutex<Option<sysinfo::System>>,
}

impl SysinfoProbe {
    /// Creates a probe that lazily initialises its `sysinfo` handle.
    pub fn new() -> Self {
        Self::with_system(sysinfo::System::new().ok())
    }

    /// Creates a probe around an existing `sysinfo::System` handle (or none when unavailable).
    pub fn with_system(system: Option<sysinfo::System>) -> Self {
        Self {
            system: Mutex::new(system),
        }
    }
}

impl Default for SysinfoProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryProbe for SysinfoProbe {
    fn free_ratio(&self) -> Option<f64> {
        let Ok(mut guard) = self.system.lock() else {
            return None;
        };
        let system = guard.as_mut()?;
        system.refresh_memory_specifics(sysinfo::MemoryRefreshKind::nothing().with_ram());
        let total = system.total_memory();
        if total == 0 {
            return None;
        }
        Some((system.available_memory() as f64 / total as f64).clamp(0.0, 1.0))
    }
}

/// Deterministic probe whose reading tests can flip at will.
#[derive(Debug, Default)]
pub struct FixedMemoryProbe {
    ratio_bits: AtomicU64,
    reading: AtomicBool,
}

impl FixedMemoryProbe {
    /// Creates a probe that always reports `ratio`.
    pub fn new(ratio: f64) -> Self {
        let probe = Self::default();
        probe.set_ratio(ratio);
        probe
    }

    /// Creates a probe that reports nothing (simulating an unsupported host).
    pub fn unavailable() -> Self {
        Self::default()
    }

    /// Replaces the reported ratio.
    pub fn set_ratio(&self, ratio: f64) {
        self.ratio_bits.store(ratio.to_bits(), Ordering::SeqCst);
        self.reading.store(true, Ordering::SeqCst);
    }
}

impl MemoryProbe for FixedMemoryProbe {
    fn free_ratio(&self) -> Option<f64> {
        if !self.reading.load(Ordering::SeqCst) {
            return None;
        }
        Some(f64::from_bits(self.ratio_bits.load(Ordering::SeqCst)))
    }
}

#[derive(Debug)]
struct GateState {
    last_free_ratio: f64,
    throttled_since: Option<Instant>,
}

/// RAM pressure gate that withholds exec permits while free memory is below the threshold.
#[derive(Debug)]
pub struct RamGate {
    probe: Arc<dyn MemoryProbe>,
    min_free_ratio: f64,
    state: Mutex<GateState>,
    throttled_tx: watch::Sender<bool>,
    throttle_ms_total: AtomicU64,
}

impl RamGate {
    /// Builds a gate that throttles when `probe` reports less than `min_free_ratio` free RAM.
    pub fn new(probe: Arc<dyn MemoryProbe>, min_free_ratio: f64) -> Self {
        let (throttled_tx, _) = watch::channel(false);
        Self {
            probe,
            min_free_ratio,
            state: Mutex::new(GateState {
                last_free_ratio: 1.0,
                throttled_since: None,
            }),
            throttled_tx,
            throttle_ms_total: AtomicU64::new(0),
        }
    }

    /// Returns the configured free-RAM threshold.
    pub fn min_free_ratio(&self) -> f64 {
        self.min_free_ratio
    }

    /// Samples the probe and updates the throttle state.
    ///
    /// Returns the newly throttled state. Time spent throttled is acumulated into
    /// [`RamGate::throttle_ms_total`].
    pub fn refresh(&self) -> bool {
        let ratio = match self.probe.free_ratio() {
            Some(ratio) => ratio,
            None => return self.is_throttled(),
        };
        self.apply_ratio(ratio, Instant::now())
    }

    /// Applies an explicit ratio reading (used by [`RamGate::refresh`] and deterministic tests).
    pub fn apply_ratio(&self, ratio: f64, now: Instant) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        state.last_free_ratio = ratio;
        let should_throttle = self.min_free_ratio > 0.0 && ratio < self.min_free_ratio;

        match (should_throttle, state.throttled_since) {
            (true, None) => {
                state.throttled_since = Some(now);
                self.throttled_tx.send_replace(true);
            }
            (false, Some(since)) => {
                let elapsed = now.saturating_duration_since(since);
                self.throttle_ms_total
                    .fetch_add(elapsed.as_millis() as u64, Ordering::Relaxed);
                state.throttled_since = None;
                self.throttled_tx.send_replace(false);
            }
            _ => {}
        }
        should_throttle
    }

    /// Returns `true` while exec permits are withheld.
    pub fn is_throttled(&self) -> bool {
        *self.throttled_tx.borrow()
    }

    /// Returns the last observed free RAM ratio.
    pub fn last_free_ratio(&self) -> f64 {
        self.state
            .lock()
            .map(|state| state.last_free_ratio)
            .unwrap_or(1.0)
    }

    /// Returns cumulative wall-clock milliseconds spent in the throttled state.
    pub fn throttle_ms_total(&self) -> u64 {
        let running = self
            .state
            .lock()
            .ok()
            .and_then(|state| state.throttled_since)
            .map(|since| since.elapsed().as_millis() as u64)
            .unwrap_or(0);
        self.throttle_ms_total
            .load(Ordering::Relaxed)
            .saturating_add(running)
    }

    /// Subscribes to throttle state changes.
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.throttled_tx.subscribe()
    }

    /// Drives the periodic monitor until `interval` ticks forever (callers abort the task).
    ///
    /// The `sysinfo` refresh walks the host's memory tables synchronously and its handle sits
    /// behind a std mutex, so it runs on the blocking pool: a Tokio worker thread never stalls
    /// (or holds a synchronous lock) while the host is sampled.
    pub async fn monitor_loop(self: Arc<Self>, interval: Duration) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let gate = Arc::clone(&self);
            if tokio::task::spawn_blocking(move || gate.refresh())
                .await
                .is_err()
            {
                // The blocking pool is gone (runtime shutting down): stop monitoring.
                return;
            }
        }
    }
}

/// One bounded semaphore pool with live usage accounting.
#[derive(Debug)]
struct Pool {
    limit: usize,
    semaphore: Arc<Semaphore>,
    in_use: AtomicU64,
}

impl Pool {
    fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            semaphore: Arc::new(Semaphore::new(limit.max(1))),
            in_use: AtomicU64::new(0),
        }
    }

    fn status(&self) -> PoolStatus {
        PoolStatus {
            limit: self.limit,
            in_use: self.in_use.load(Ordering::Relaxed) as usize,
            available: self.semaphore.available_permits(),
        }
    }
}

/// RAII permit for one I/O slot.
#[derive(Debug)]
#[must_use = "dropping the permit immediately frees the I/O slot"]
pub struct IoPermit {
    pool: Arc<Pool>,
    _permit: OwnedSemaphorePermit,
    waited: Duration,
}

impl IoPermit {
    /// Returns how long this permit waited for a free slot.
    pub fn waited(&self) -> Duration {
        self.waited
    }
}

impl Drop for IoPermit {
    fn drop(&mut self) {
        self.pool.in_use.fetch_sub(1, Ordering::Relaxed);
    }
}

/// RAII permit for one local exec slot.
#[derive(Debug)]
#[must_use = "dropping the permit immediately frees the exec slot"]
pub struct ExecPermit {
    pool: Arc<Pool>,
    _permit: OwnedSemaphorePermit,
    queue_wait: Duration,
    ram_wait: Duration,
}

impl ExecPermit {
    /// Returns total time spent waiting for a slot (including RAM-gate pauses).
    pub fn queue_wait(&self) -> Duration {
        self.queue_wait
    }

    /// Returns the subset of [`ExecPermit::queue_wait`] spent paused by the RAM gate.
    pub fn ram_wait(&self) -> Duration {
        self.ram_wait
    }
}

impl Drop for ExecPermit {
    fn drop(&mut self) {
        self.pool.in_use.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Dual semaphore scheduler paired with a [`RamGate`].
#[derive(Debug)]
pub struct Scheduler {
    io: Arc<Pool>,
    exec: Arc<Pool>,
    gate: Arc<RamGate>,
    exec_queue_wait_ms: AtomicU64,
    /// Per-endpoint AIMD windows shared by every session of this broker.
    aimd: Arc<AimdBuckets>,
}

impl Scheduler {
    /// Builds a scheduler with explicit pool sizes and RAM gate.
    pub fn new(max_io: usize, max_exec: usize, gate: Arc<RamGate>) -> Self {
        Self::with_aimd(max_io, max_exec, gate, AimdConfig::default())
    }

    /// Builds a scheduler with an explicit AIMD tuning for the endpoint buckets.
    pub fn with_aimd(max_io: usize, max_exec: usize, gate: Arc<RamGate>, aimd: AimdConfig) -> Self {
        Self {
            io: Arc::new(Pool::new(max_io)),
            exec: Arc::new(Pool::new(max_exec)),
            gate,
            exec_queue_wait_ms: AtomicU64::new(0),
            aimd: Arc::new(AimdBuckets::new(aimd)),
        }
    }

    /// Returns the shared AIMD bucket registry.
    pub fn aimd(&self) -> &Arc<AimdBuckets> {
        &self.aimd
    }

    /// Snapshot of every AIMD bucket for operator views.
    pub fn aimd_status(&self) -> Vec<AimdBucketStatus> {
        self.aimd.status()
    }

    /// Returns the RAM gate.
    pub fn gate(&self) -> &Arc<RamGate> {
        &self.gate
    }

    /// Returns the configured I/O concurrency ceiling.
    pub fn max_io_concurrency(&self) -> usize {
        self.io.limit
    }

    /// Returns the configured exec concurrency ceiling.
    pub fn max_exec_concurrency(&self) -> usize {
        self.exec.limit
    }

    /// Returns the current I/O pool state.
    pub fn io_status(&self) -> PoolStatus {
        self.io.status()
    }

    /// Returns the current exec pool state.
    pub fn exec_status(&self) -> PoolStatus {
        self.exec.status()
    }

    /// Returns cumulative exec queue wait in milliseconds.
    pub fn exec_queue_wait_ms(&self) -> u64 {
        self.exec_queue_wait_ms.load(Ordering::Relaxed)
    }

    /// Acquires one I/O permit, waiting for a free slot when the pool is saturated.
    pub async fn acquire_io(&self) -> Result<IoPermit, BrokerError> {
        let started = Instant::now();
        let permit = self
            .io
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| BrokerError::InvalidRequest("I/O scheduler is closed".to_string()))?;
        self.io.in_use.fetch_add(1, Ordering::Relaxed);
        Ok(IoPermit {
            pool: Arc::clone(&self.io),
            _permit: permit,
            waited: started.elapsed(),
        })
    }

    /// Acquires one I/O permit, or returns `None` when `cancel` fires while waiting.
    ///
    /// A caller that can be cancelled (a stalled session's wrap-up request, a session
    /// cancelled by the client) must never stay queued for a slot it no longer needs.
    pub async fn acquire_io_or_cancel(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<IoPermit>, BrokerError> {
        tokio::select! {
            _ = cancel.cancelled() => Ok(None),
            permit = self.acquire_io() => permit.map(Some),
        }
    }

    /// Acquires one exec permit, pausing while the RAM gate withholds permits.
    pub async fn acquire_exec(&self) -> Result<ExecPermit, BrokerError> {
        let started = Instant::now();
        let mut ram_wait = Duration::ZERO;

        loop {
            let mut throttled = self.gate.subscribe();
            if *throttled.borrow_and_update() {
                let ram_started = Instant::now();
                let _ = throttled.wait_for(|throttled| !*throttled).await;
                ram_wait = ram_wait.saturating_add(ram_started.elapsed());
            }

            let permit = self
                .exec
                .semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| BrokerError::InvalidRequest("exec scheduler is closed".to_string()))?;

            if self.gate.is_throttled() {
                // Memory dropped below the threshold while we queued: hand the slot back and retry.
                drop(permit);
                continue;
            }

            self.exec.in_use.fetch_add(1, Ordering::Relaxed);
            let queue_wait = started.elapsed();
            self.exec_queue_wait_ms
                .fetch_add(queue_wait.as_millis() as u64, Ordering::Relaxed);
            return Ok(ExecPermit {
                pool: Arc::clone(&self.exec),
                _permit: permit,
                queue_wait,
                ram_wait,
            });
        }
    }

    /// Returns live pool and RAM-gate state.
    pub fn queue_status(&self) -> crate::protocol::QueueStatus {
        crate::protocol::QueueStatus {
            io: self.io_status(),
            exec: self.exec_status(),
            ram_throttled: self.gate.is_throttled(),
            ram_free_ratio: self.gate.last_free_ratio(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn gate_throttles_below_threshold_and_accumulates_throttle_time() {
        let probe = Arc::new(FixedMemoryProbe::new(0.5));
        let gate = RamGate::new(probe.clone(), 0.2);
        let start = Instant::now();

        assert!(!gate.apply_ratio(0.5, start), "ample RAM must not throttle");
        assert_eq!(gate.throttle_ms_total(), 0);
        assert!(!gate.is_throttled());

        assert!(gate.apply_ratio(0.1, start + Duration::from_millis(10)));
        assert!(gate.is_throttled(), "low RAM must throttle exec permits");

        assert!(!gate.apply_ratio(0.9, start + Duration::from_millis(260)));
        assert!(!gate.is_throttled());
        assert_eq!(gate.throttle_ms_total(), 250);
        assert!((gate.last_free_ratio() - 0.9).abs() < f64::EPSILON);
    }

    #[test]
    fn gate_ignores_unavailable_probe_readings() {
        let probe = Arc::new(FixedMemoryProbe::unavailable());
        let gate = RamGate::new(probe, 0.2);
        assert!(!gate.refresh());
        assert!(!gate.is_throttled());

        let available = Arc::new(FixedMemoryProbe::new(0.05));
        let gate = RamGate::new(available, 0.2);
        assert!(gate.refresh(), "real ratio below threshold must throttle");
    }

    #[tokio::test]
    async fn gate_notifies_waiters_on_state_change() {
        let probe = Arc::new(FixedMemoryProbe::new(0.05));
        let gate = Arc::new(RamGate::new(probe.clone(), 0.2));
        gate.refresh();
        assert!(gate.is_throttled());

        let mut rx = gate.subscribe();
        probe.set_ratio(0.8);
        let waiter = tokio::spawn(async move {
            rx.wait_for(|throttled| !*throttled)
                .await
                .map(|value| *value)
        });
        gate.refresh();
        let resumed = waiter.await.expect("join").expect("watch alive");
        assert!(!resumed);
    }

    #[tokio::test]
    async fn exec_pool_enforces_concurrency_limit() {
        let gate = Arc::new(RamGate::new(Arc::new(FixedMemoryProbe::new(0.9)), 0.2));
        let scheduler = Arc::new(Scheduler::new(4, 2, gate));
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let scheduler = Arc::clone(&scheduler);
            let live = Arc::clone(&live);
            let peak = Arc::clone(&peak);
            handles.push(tokio::spawn(async move {
                let permit = scheduler.acquire_exec().await.expect("exec permit");
                let current = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                live.fetch_sub(1, Ordering::SeqCst);
                drop(permit);
            }));
        }
        for handle in handles {
            handle.await.expect("join");
        }

        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "exec limit must be enforced"
        );
        assert_eq!(
            scheduler.exec_status().in_use,
            0,
            "permits must be released"
        );
        assert_eq!(scheduler.exec_status().available, 2);
        assert!(scheduler.exec_queue_wait_ms() > 0);
    }

    #[tokio::test]
    async fn io_pool_enforces_concurrency_limit() {
        let gate = Arc::new(RamGate::new(Arc::new(FixedMemoryProbe::new(0.9)), 0.2));
        let scheduler = Arc::new(Scheduler::new(3, 1, gate));
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..7 {
            let scheduler = Arc::clone(&scheduler);
            let live = Arc::clone(&live);
            let peak = Arc::clone(&peak);
            handles.push(tokio::spawn(async move {
                let permit = scheduler.acquire_io().await.expect("io permit");
                let current = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(15)).await;
                live.fetch_sub(1, Ordering::SeqCst);
                drop(permit);
            }));
        }
        for handle in handles {
            handle.await.expect("join");
        }

        assert_eq!(peak.load(Ordering::SeqCst), 3, "io limit must be enforced");
        assert_eq!(scheduler.io_status().in_use, 0);
    }

    #[tokio::test]
    async fn io_acquisition_gives_up_when_the_caller_is_cancelled() {
        let gate = Arc::new(RamGate::new(Arc::new(FixedMemoryProbe::new(0.9)), 0.2));
        let scheduler = Arc::new(Scheduler::new(1, 1, gate));
        let held = scheduler.acquire_io().await.expect("only permit");

        let cancel = CancellationToken::new();
        let waiting = {
            let scheduler = Arc::clone(&scheduler);
            let cancel = cancel.clone();
            tokio::spawn(async move { scheduler.acquire_io_or_cancel(&cancel).await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            scheduler.io_status().in_use,
            1,
            "the waiter must still be queued behind the held permit"
        );

        cancel.cancel();
        let acquired = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("cancellation must release the wait")
            .expect("join")
            .expect("scheduler stays open");
        assert!(
            acquired.is_none(),
            "no permit may be handed to a cancelled waiter"
        );
        drop(held);
        assert_eq!(scheduler.io_status().in_use, 0);
    }

    #[tokio::test]
    async fn exec_acquisition_pauses_while_ram_is_low() {
        let probe = Arc::new(FixedMemoryProbe::new(0.05));
        let gate = Arc::new(RamGate::new(probe.clone(), 0.2));
        gate.refresh();
        let scheduler = Arc::new(Scheduler::new(2, 2, Arc::clone(&gate)));

        let waiting = {
            let scheduler = Arc::clone(&scheduler);
            tokio::spawn(async move {
                let permit = scheduler.acquire_exec().await.expect("exec permit");
                permit.ram_wait()
            })
        };

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            scheduler.exec_status().in_use,
            0,
            "no exec slot may be handed out while throttled"
        );

        probe.set_ratio(0.75);
        gate.refresh();
        let ram_wait = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("permit must arrive after RAM recovers")
            .expect("join");
        assert!(ram_wait >= Duration::from_millis(20), "got {ram_wait:?}");
        assert_eq!(scheduler.exec_status().in_use, 0);
    }

    #[tokio::test]
    async fn monitor_loop_samples_the_probe_periodically() {
        let probe = Arc::new(FixedMemoryProbe::new(0.9));
        let gate = Arc::new(RamGate::new(probe.clone(), 0.2));
        let monitor = tokio::spawn(Arc::clone(&gate).monitor_loop(Duration::from_millis(10)));

        probe.set_ratio(0.05);
        let throttled = tokio::time::timeout(Duration::from_secs(5), async {
            while !gate.is_throttled() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(throttled.is_ok(), "monitor loop must observe low RAM");
        monitor.abort();
    }

    /// A probe that blocks the calling thread, like a real `sysinfo` refresh under load.
    #[derive(Debug, Default)]
    struct BlockingProbe {
        calls: AtomicUsize,
        hold: Duration,
    }

    impl MemoryProbe for BlockingProbe {
        fn free_ratio(&self) -> Option<f64> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.hold);
            Some(0.9)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn monitor_loop_keeps_the_blocking_probe_off_the_async_thread() {
        let hold = Duration::from_millis(200);
        let probe = Arc::new(BlockingProbe {
            calls: AtomicUsize::new(0),
            hold,
        });
        let gate = Arc::new(RamGate::new(probe.clone(), 0.2));
        let monitor = tokio::spawn(Arc::clone(&gate).monitor_loop(Duration::from_millis(1)));

        // The probe is now sleeping on the blocking pool. If it ran inline on the single
        // async worker, this timer could only fire after the sleep finished.
        let started = Instant::now();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let elapsed = started.elapsed();
        assert_eq!(
            probe.calls.load(Ordering::SeqCst),
            1,
            "the monitor must have sampled the probe"
        );
        assert!(
            elapsed < hold,
            "the async thread was blocked by the probe for {elapsed:?}"
        );
        monitor.abort();
    }
}
