//! Per-endpoint AIMD concurrency windows shared by every bee of a swarm.
//!
//! One bucket exists per `(normalized base URL, API-key fingerprint, model)`. A bucket
//! starts at a configured window, halves it (down to one) whenever the endpoint rate-limits
//! an attempt, and grows it back by one after a full window of consecutive successes. A
//! rate-limited bucket also cools down before handing out the next permit, so a swarm
//! stops hammering an endpoint that asked it to slow down instead of retrying each
//! request on its own exponential backoff.
//!
//! The fingerprint is a BLAKE3 hash of the key: buckets for different keys never share a
//! window, and the key itself is never stored or logged.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{AttemptOutcome, LlmError};

/// Shortest cooldown applied after a rate-limit response, even with `Retry-After: 0`.
const MIN_COOLDOWN: Duration = Duration::from_millis(250);

/// Longest cooldown honoured, so a bogus header cannot park a bucket forever.
const MAX_COOLDOWN: Duration = Duration::from_secs(60);

/// Static tuning of the AIMD buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AimdConfig {
    /// Upper bound of one bucket's window.
    pub max_concurrency: usize,
    /// Window a bucket starts with; `0` starts at [`Self::max_concurrency`].
    pub initial_concurrency: usize,
    /// Cooldown after a rate-limit response that carries no `Retry-After`.
    pub cooldown: Duration,
    /// Maximum random extra delay spread over waiting requests.
    pub jitter: Duration,
}

impl Default for AimdConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 16,
            initial_concurrency: 0,
            cooldown: Duration::from_secs(2),
            jitter: Duration::from_millis(250),
        }
    }
}

impl AimdConfig {
    /// Reads the `[limits]` AIMD keys.
    pub fn from_limits(limits: &workbee_core::LimitsConfig) -> Self {
        let ceiling = if limits.aimd_max_concurrency == 0 {
            limits.max_io_concurrency.max(1)
        } else {
            limits.aimd_max_concurrency
        };
        Self {
            max_concurrency: ceiling,
            initial_concurrency: limits.aimd_initial_concurrency.min(ceiling),
            cooldown: Duration::from_millis(limits.aimd_cooldown_ms).max(Duration::from_millis(1)),
            jitter: Duration::from_millis(limits.aimd_jitter_ms),
        }
    }
}

/// Identity of one AIMD bucket: endpoint, key fingerprint, and model.
///
/// The endpoint is the configured base URL without its trailing slash; the fingerprint is a
/// truncated BLAKE3 hash of the API key (or `none` when the endpoint is unauthenticated).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttemptKey {
    endpoint: String,
    key_fingerprint: String,
    model: String,
}

impl AttemptKey {
    /// Builds the bucket key for one request.
    pub fn new(base_url: &str, api_key: Option<&str>, model: &str) -> Self {
        Self {
            endpoint: normalize_endpoint(base_url),
            key_fingerprint: fingerprint_key(api_key),
            model: model.trim().to_string(),
        }
    }

    /// Normalized base URL of the bucket.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Irreversible key fingerprint of the bucket.
    pub fn key_fingerprint(&self) -> &str {
        &self.key_fingerprint
    }

    /// Model of the bucket.
    pub fn model(&self) -> &str {
        &self.model
    }
}

impl fmt::Display for AttemptKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} · {} · {}",
            self.endpoint, self.model, self.key_fingerprint
        )
    }
}

/// Trims whitespace and trailing slashes so `http://h/v1` and `http://h/v1/` share a bucket.
fn normalize_endpoint(base_url: &str) -> String {
    base_url.trim().trim_end_matches('/').to_string()
}

/// Irreversible short fingerprint of an API key; never reveals the key.
pub fn fingerprint_key(api_key: Option<&str>) -> String {
    match api_key.map(str::trim).filter(|key| !key.is_empty()) {
        Some(key) => {
            let hash = blake3::hash(key.as_bytes());
            format!("key:{}", &hash.to_hex()[..16])
        }
        None => "none".to_string(),
    }
}

/// One bucket's live state, as reported to operators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AimdBucketStatus {
    /// Normalized base URL of the endpoint.
    pub endpoint: String,
    /// Irreversible API-key fingerprint (`key:…` or `none`).
    pub key_fingerprint: String,
    /// Model the bucket was created for.
    pub model: String,
    /// Current AIMD window.
    pub cwnd: u32,
    /// Configured window ceiling.
    pub max_cwnd: u32,
    /// Attempts currently holding a bucket permit.
    pub in_flight: u32,
    /// Milliseconds left of the shared cooldown; `0` when the bucket may send.
    pub cooldown_ms_remaining: u64,
    /// How many times a rate-limit wave halved the window.
    pub halvings: u64,
    /// Attempts admitted through this bucket since the broker started.
    pub admitted: u64,
}

#[derive(Debug)]
struct BucketState {
    cwnd: u32,
    max_cwnd: u32,
    in_flight: u32,
    cooldown_until: Option<Instant>,
    /// Consecutive successes since the last window increase.
    successes: u32,
    /// Increments on every rate-limit wave, so status changes invalidate waiters.
    generation: u64,
    halvings: u64,
    admitted: u64,
}

/// One endpoint bucket shared across sessions.
#[derive(Debug)]
struct Bucket {
    state: Mutex<BucketState>,
    changed: watch::Sender<u64>,
    config: AimdConfig,
}

impl Bucket {
    fn new(config: AimdConfig) -> Self {
        let initial = if config.initial_concurrency == 0 {
            config.max_concurrency
        } else {
            config.initial_concurrency.clamp(1, config.max_concurrency)
        };
        let (changed, _) = watch::channel(0);
        Self {
            state: Mutex::new(BucketState {
                cwnd: initial as u32,
                max_cwnd: config.max_concurrency as u32,
                in_flight: 0,
                cooldown_until: None,
                successes: 0,
                generation: 0,
                halvings: 0,
                admitted: 0,
            }),
            changed,
            config,
        }
    }

    fn lock(&self) -> MutexGuard<'_, BucketState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn bump(&self) {
        let next = {
            let state = self.lock();
            state.generation
        };
        // Notify without holding the state lock: a waiter re-checks under the lock.
        self.changed.send_replace(next);
    }

    /// Small spread so a released wave does not retry in lockstep.
    fn jitter(&self) -> Duration {
        if self.config.jitter.is_zero() {
            return Duration::ZERO;
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_nanos() as u128)
            .unwrap_or(0);
        let spread = self.config.jitter.as_nanos().max(1);
        Duration::from_nanos((nanos % spread) as u64)
    }

    /// Returns this bucket's operator-facing snapshot.
    pub fn status(&self, key: &AttemptKey) -> AimdBucketStatus {
        let state = self.lock();
        let now = Instant::now();
        AimdBucketStatus {
            endpoint: key.endpoint.clone(),
            key_fingerprint: key.key_fingerprint.clone(),
            model: key.model.clone(),
            cwnd: state.cwnd,
            max_cwnd: state.max_cwnd,
            in_flight: state.in_flight,
            cooldown_ms_remaining: state
                .cooldown_until
                .filter(|until| *until > now)
                .map(|until| (until - now).as_millis() as u64)
                .unwrap_or(0),
            halvings: state.halvings,
            admitted: state.admitted,
        }
    }
}

/// RAII permit for one slot of a bucket's window.
///
/// Dropping it frees the slot and wakes the next waiter.
#[derive(Debug)]
#[must_use = "dropping the permit immediately frees the bucket slot"]
pub struct AimdPermit {
    bucket: Arc<Bucket>,
}

impl Drop for AimdPermit {
    fn drop(&mut self) {
        {
            let mut state = self.bucket.lock();
            state.in_flight = state.in_flight.saturating_sub(1);
        }
        self.bucket.bump();
    }
}

/// All endpoint buckets of one broker process.
#[derive(Debug)]
pub struct AimdBuckets {
    config: AimdConfig,
    buckets: Mutex<BTreeMap<AttemptKey, Arc<Bucket>>>,
}

impl AimdBuckets {
    /// Creates an empty registry.
    pub fn new(config: AimdConfig) -> Self {
        Self {
            config,
            buckets: Mutex::new(BTreeMap::new()),
        }
    }

    /// Returns the tuning this registry uses.
    pub fn config(&self) -> AimdConfig {
        self.config
    }

    fn buckets(&self) -> MutexGuard<'_, BTreeMap<AttemptKey, Arc<Bucket>>> {
        self.buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Returns the bucket of `key`, creating it on first use.
    fn bucket(&self, key: &AttemptKey) -> Arc<Bucket> {
        if let Some(bucket) = self.buckets().get(key) {
            return Arc::clone(bucket);
        }
        let mut buckets = self.buckets();
        Arc::clone(
            buckets
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Bucket::new(self.config))),
        )
    }

    /// Waits for a bucket slot, honouring the shared cooldown first.
    ///
    /// No I/O permit is held while this waits: the caller acquires the scheduler slot only
    /// after this future resolves.
    pub async fn acquire(
        &self,
        key: &AttemptKey,
        cancel: &CancellationToken,
    ) -> Result<AimdPermit, LlmError> {
        let bucket = self.bucket(key);
        let mut seen = bucket.changed.subscribe();
        loop {
            if cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }
            let wait = {
                let mut state = bucket.lock();
                let now = Instant::now();
                match state.cooldown_until {
                    Some(until) if until > now => Some(until - now + bucket.jitter()),
                    Some(_) => {
                        state.cooldown_until = None;
                        None
                    }
                    None => None,
                }
            };
            if let Some(wait) = wait {
                tokio::select! {
                    _ = cancel.cancelled() => return Err(LlmError::Cancelled),
                    _ = seen.changed() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
                continue;
            }
            {
                let mut state = bucket.lock();
                if state.in_flight < state.cwnd {
                    state.in_flight += 1;
                    state.admitted += 1;
                    return Ok(AimdPermit {
                        bucket: Arc::clone(&bucket),
                    });
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(LlmError::Cancelled),
                _ = seen.changed() => {}
            }
        }
    }

    /// Applies one attempt outcome to its bucket.
    ///
    /// A rate-limit response (429/529) halves the window once per cooldown wave and sets the
    /// shared cooldown to the endpoint's `Retry-After` (or the configured default). A success
    /// grows the window by one after a full window of consecutive successes.
    pub fn record(&self, key: &AttemptKey, outcome: AttemptOutcome) {
        let bucket = self.bucket(key);
        let now = Instant::now();
        let mut notify = false;
        {
            let mut state = bucket.lock();
            match outcome {
                AttemptOutcome::Success => {
                    if state.cwnd < state.max_cwnd {
                        state.successes += 1;
                        if state.successes >= state.cwnd {
                            state.successes = 0;
                            state.cwnd += 1;
                            notify = true;
                        }
                    }
                }
                AttemptOutcome::Retryable {
                    status,
                    retry_after,
                }
                | AttemptOutcome::Failed {
                    status,
                    retry_after,
                } if matches!(status, Some(429 | 529)) => {
                    let requested = retry_after.unwrap_or(bucket.config.cooldown);
                    let cooldown = requested.clamp(MIN_COOLDOWN, MAX_COOLDOWN);
                    let until = now + cooldown;
                    let cooling = state.cooldown_until.is_some_and(|current| current > now);
                    state.cooldown_until = Some(match state.cooldown_until {
                        Some(current) if current > until => current,
                        _ => until,
                    });
                    if !cooling {
                        // One halving per wave: every 429 of the same wave sees the cooldown
                        // the first one installed and leaves the window alone.
                        state.cwnd = (state.cwnd / 2).max(1);
                        state.successes = 0;
                        state.halvings += 1;
                        state.generation += 1;
                        notify = true;
                    }
                }
                AttemptOutcome::Retryable { .. } | AttemptOutcome::Failed { .. } => {}
            }
        }
        if notify {
            bucket.bump();
        }
    }

    /// Snapshot of one bucket (created on demand), for operators and tests.
    pub fn status_for(&self, key: &AttemptKey) -> AimdBucketStatus {
        self.bucket(key).status(key)
    }

    /// Snapshot of every bucket, ordered by endpoint, model, then fingerprint.
    pub fn status(&self) -> Vec<AimdBucketStatus> {
        self.buckets()
            .iter()
            .map(|(key, bucket)| bucket.status(key))
            .collect()
    }
}

impl Default for AimdBuckets {
    fn default() -> Self {
        Self::new(AimdConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn config() -> AimdConfig {
        AimdConfig {
            max_concurrency: 8,
            initial_concurrency: 0,
            cooldown: Duration::from_millis(120),
            jitter: Duration::ZERO,
        }
    }

    fn key(model: &str) -> AttemptKey {
        AttemptKey::new("http://127.0.0.1:11434/v1/", Some("sk-test"), model)
    }

    fn rate_limited(retry_after: Option<Duration>) -> AttemptOutcome {
        AttemptOutcome::Retryable {
            status: Some(429),
            retry_after,
        }
    }

    #[test]
    fn the_key_normalizes_the_endpoint_and_never_contains_the_key() {
        let a = AttemptKey::new("http://h/v1/", Some("sk-secret"), "m");
        let b = AttemptKey::new(" http://h/v1 ", Some("sk-secret"), "m");
        assert_eq!(a, b);
        assert_eq!(a.endpoint(), "http://h/v1");
        assert!(!a.key_fingerprint().contains("sk-secret"));
        assert!(!format!("{a:?}").contains("sk-secret"));
        assert_eq!(a.key_fingerprint(), b.key_fingerprint());
        assert_ne!(
            a.key_fingerprint(),
            AttemptKey::new("http://h/v1", Some("sk-other"), "m").key_fingerprint(),
            "different keys must land in different buckets"
        );
        assert_eq!(
            AttemptKey::new("http://h/v1", None, "m").key_fingerprint(),
            "none"
        );
    }

    #[tokio::test]
    async fn a_rate_limit_halves_once_per_wave_and_sets_the_cooldown() {
        let buckets = AimdBuckets::new(config());
        let main = key("m");
        assert_eq!(buckets.status_for(&main).cwnd, 8);

        buckets.record(&main, rate_limited(None));
        let status = buckets.status_for(&main);
        assert_eq!(status.cwnd, 4, "one 429 halves the window");
        assert!(status.cooldown_ms_remaining > 0);

        // A second 429 of the same wave must not halve again.
        buckets.record(&main, rate_limited(None));
        assert_eq!(buckets.status_for(&main).cwnd, 4);
        assert_eq!(buckets.status_for(&main).halvings, 1);

        // 529 is a rate limit too.
        let other = key("other");
        buckets.record(
            &other,
            AttemptOutcome::Failed {
                status: Some(529),
                retry_after: None,
            },
        );
        assert_eq!(buckets.status_for(&other).cwnd, 4);
    }

    #[tokio::test]
    async fn the_window_never_drops_below_one_and_grows_back_linearly() {
        let buckets = AimdBuckets::new(AimdConfig {
            max_concurrency: 4,
            initial_concurrency: 1,
            cooldown: Duration::from_millis(1),
            jitter: Duration::ZERO,
        });
        let key = key("m");
        for _ in 0..10 {
            buckets.record(&key, rate_limited(None));
        }
        assert_eq!(buckets.status_for(&key).cwnd, 1);

        for _ in 0..1 {
            buckets.record(&key, AttemptOutcome::Success);
        }
        assert_eq!(
            buckets.status_for(&key).cwnd,
            2,
            "one window of successes raises cwnd by one"
        );
        for _ in 0..2 {
            buckets.record(&key, AttemptOutcome::Success);
        }
        assert_eq!(buckets.status_for(&key).cwnd, 3);
        for _ in 0..20 {
            buckets.record(&key, AttemptOutcome::Success);
        }
        assert_eq!(
            buckets.status_for(&key).cwnd,
            4,
            "the window stops at the configured maximum"
        );
    }

    #[tokio::test]
    async fn five_hundreds_do_not_touch_the_window() {
        let buckets = AimdBuckets::new(config());
        let key = key("m");
        buckets.record(
            &key,
            AttemptOutcome::Retryable {
                status: Some(500),
                retry_after: None,
            },
        );
        buckets.record(
            &key,
            AttemptOutcome::Failed {
                status: Some(503),
                retry_after: None,
            },
        );
        assert_eq!(buckets.status_for(&key).cwnd, 8);
        assert_eq!(buckets.status_for(&key).cooldown_ms_remaining, 0);
    }

    #[tokio::test]
    async fn a_cooling_bucket_hands_out_no_permit_until_the_cooldown_ends() {
        let buckets = Arc::new(AimdBuckets::new(config()));
        let key = key("m");
        buckets.record(&key, rate_limited(Some(Duration::from_millis(150))));

        let cancel = CancellationToken::new();
        let started = Instant::now();
        let waiter = {
            let buckets = Arc::clone(&buckets);
            let key = key.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move { buckets.acquire(&key, &cancel).await })
        };
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!waiter.is_finished(), "no permit during the cooldown");
        let permit = waiter.await.expect("join").expect("permit");
        assert!(
            started.elapsed() >= Duration::from_millis(140),
            "waited {:?}",
            started.elapsed()
        );
        drop(permit);
    }

    #[tokio::test]
    async fn a_bucket_never_lends_more_than_its_window() {
        let buckets = Arc::new(AimdBuckets::new(AimdConfig {
            max_concurrency: 2,
            initial_concurrency: 0,
            cooldown: Duration::from_millis(1),
            jitter: Duration::ZERO,
        }));
        let key = key("m");
        let cancel = CancellationToken::new();
        let first = buckets.acquire(&key, &cancel).await.expect("first");
        let second = buckets.acquire(&key, &cancel).await.expect("second");

        let waiting = {
            let buckets = Arc::clone(&buckets);
            let key = key.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move { buckets.acquire(&key, &cancel).await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiting.is_finished(), "the window is full");
        drop(first);
        let third = waiting.await.expect("join").expect("third");
        assert_eq!(buckets.status_for(&key).in_flight, 2);
        drop(second);
        drop(third);
        assert_eq!(buckets.status_for(&key).in_flight, 0);
    }

    #[tokio::test]
    async fn separate_models_and_endpoints_have_separate_windows() {
        let buckets = AimdBuckets::new(config());
        let chatty = AttemptKey::new("http://h/v1", Some("k"), "slow");
        let other_model = AttemptKey::new("http://h/v1", Some("k"), "fast");
        let other_endpoint = AttemptKey::new("http://g/v1", Some("k"), "slow");
        buckets.record(&chatty, rate_limited(None));
        buckets.record(&chatty, rate_limited(None));
        buckets.record(&chatty, rate_limited(None));
        assert_eq!(buckets.status_for(&chatty).cwnd, 4);
        assert_eq!(buckets.status_for(&other_model).cwnd, 8);
        assert_eq!(buckets.status_for(&other_endpoint).cwnd, 8);
        assert_eq!(buckets.status().len(), 3);
    }

    #[tokio::test]
    async fn a_cancelled_waiter_leaves_the_bucket_untouched() {
        let buckets = Arc::new(AimdBuckets::new(config()));
        let key = key("m");
        buckets.record(&key, rate_limited(Some(Duration::from_secs(5))));
        let cancel = CancellationToken::new();
        let waiter = {
            let buckets = Arc::clone(&buckets);
            let key = key.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move { buckets.acquire(&key, &cancel).await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();
        let result = waiter.await.expect("join");
        assert!(matches!(result, Err(LlmError::Cancelled)), "{result:?}");
        assert_eq!(buckets.status_for(&key).in_flight, 0);
    }
}
