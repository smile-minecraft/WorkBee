//! Real-time spending ledger for sessions, batches, and the UTC day.
//!
//! Every LLM turn reports its usage here as soon as it completes, so a runaway swarm is stopped
//! while it spends instead of after it finishes. Prices come from the endpoint's resolved
//! [`LlmPricing`] (configuration or the built-in dated table); a turn with no known price still
//! counts tokens, which keeps `[limits].daily_token_budget` enforceable in real time.
//!
//! Admission keeps its original estimate: it charges each running bee the average of today's
//! *finished* sessions, so a growing live total never makes the broker refuse a first wave it
//! would have admitted before.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use chrono::{NaiveDate, Utc};
use workbee_core::LimitsConfig;
use workbee_core::llm_config::LlmPricing;

use crate::llm::LlmUsage;

/// USD ceilings from `[limits]`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CostCaps {
    /// Ceiling of one session.
    pub session_usd: Option<f64>,
    /// Ceiling of one batch.
    pub batch_usd: Option<f64>,
    /// Ceiling of the UTC day.
    pub daily_usd: Option<f64>,
}

impl CostCaps {
    /// Reads the three optional USD ceilings.
    pub fn from_limits(limits: &LimitsConfig) -> Self {
        Self {
            session_usd: limits.session_usd_budget,
            batch_usd: limits.batch_usd_budget,
            daily_usd: limits.daily_usd_budget,
        }
    }

    /// Returns `true` when no USD ceiling is configured.
    pub fn is_empty(&self) -> bool {
        self.session_usd.is_none() && self.batch_usd.is_none() && self.daily_usd.is_none()
    }
}

/// Outcome of [`CostLedger::admit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// The session fits in the daily token budget.
    Admit,
    /// The session would exceed the daily token budget.
    Refuse {
        /// Tokens of finished sessions today.
        used: u64,
        /// Tokens reserved for running bees and the new one.
        reserved: u64,
    },
}

/// Spending of one batch, for operator views.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchSpend {
    /// Batch id shared by the sessions.
    pub batch_id: String,
    /// Sessions admitted under this batch so far.
    pub sessions: u32,
    /// Sessions still queued or running.
    pub running: u32,
    /// Input + output tokens spent by the batch.
    pub tokens: u64,
    /// Estimated cost of the batch in USD (`0` when no price is known).
    pub usd: f64,
}

/// Why a session crossed a spending ceiling.
#[derive(Debug, Clone, PartialEq)]
pub enum BudgetBreach {
    /// The session crossed `[limits].session_usd_budget`.
    Session {
        /// Cost recorded for the session.
        spent_usd: f64,
        /// Configured ceiling.
        cap_usd: f64,
    },
    /// The session's batch crossed `[limits].batch_usd_budget`.
    Batch {
        /// Batch the session belongs to.
        batch_id: String,
        /// Cost recorded for the batch.
        spent_usd: f64,
        /// Configured ceiling.
        cap_usd: f64,
    },
    /// The UTC day crossed `[limits].daily_usd_budget`.
    Daily {
        /// Cost recorded today.
        spent_usd: f64,
        /// Configured ceiling.
        cap_usd: f64,
    },
    /// The UTC day crossed `[limits].daily_token_budget`; also the fallback when no price is
    /// known for the endpoint.
    DailyTokens {
        /// Input + output tokens recorded today.
        spent: u64,
        /// Configured ceiling.
        cap: u64,
    },
}

impl std::fmt::Display for BudgetBreach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Session { spent_usd, cap_usd } => {
                write!(f, "session spent ${spent_usd:.4} of ${cap_usd:.4}")
            }
            Self::Batch {
                batch_id,
                spent_usd,
                cap_usd,
            } => write!(f, "batch {batch_id} spent ${spent_usd:.4} of ${cap_usd:.4}"),
            Self::Daily { spent_usd, cap_usd } => {
                write!(f, "today spent ${spent_usd:.4} of ${cap_usd:.4}")
            }
            Self::DailyTokens { spent, cap } => {
                write!(f, "today spent {spent} of {cap} tokens")
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    tokens: u64,
    usd: f64,
}

impl Tally {
    fn add(&mut self, tokens: u64, usd: f64) {
        self.tokens = self.tokens.saturating_add(tokens);
        self.usd += usd;
    }
}

#[derive(Debug)]
struct SessionSpend {
    batch_id: Option<String>,
    tally: Tally,
}

#[derive(Debug, Default)]
struct BatchTally {
    tally: Tally,
    sessions: u32,
    running: u32,
}

#[derive(Debug)]
struct LedgerState {
    day: NaiveDate,
    /// Everything spent today, including turns of sessions still running.
    spent: Tally,
    /// Totals of settled sessions today; admission estimates from these.
    finished: Tally,
    finished_sessions: u64,
    sessions: BTreeMap<String, SessionSpend>,
    batches: BTreeMap<String, BatchTally>,
    /// Sessions already flagged over budget, so a session arms its wrap-up once.
    breached: BTreeSet<String>,
}

impl LedgerState {
    fn today() -> Self {
        Self {
            day: Utc::now().date_naive(),
            spent: Tally::default(),
            finished: Tally::default(),
            finished_sessions: 0,
            sessions: BTreeMap::new(),
            batches: BTreeMap::new(),
            breached: BTreeSet::new(),
        }
    }

    /// Rolls over to a fresh ledger when the UTC date changed.
    fn roll(&mut self) {
        let today = Utc::now().date_naive();
        if self.day != today {
            *self = Self::today();
        }
    }
}

/// Thread-safe spending ledger shared by every session of one broker.
#[derive(Debug)]
pub struct CostLedger {
    caps: CostCaps,
    token_budget: Option<u64>,
    state: Mutex<LedgerState>,
}

impl Default for CostLedger {
    fn default() -> Self {
        Self::new(CostCaps::default(), None)
    }
}

impl CostLedger {
    /// Builds an empty ledger enforcing `caps` and the optional daily token budget.
    pub fn new(caps: CostCaps, token_budget: Option<u64>) -> Self {
        Self {
            caps,
            token_budget,
            state: Mutex::new(LedgerState::today()),
        }
    }

    /// Reads the ceilings and seeds today's finished total from `telemetry.jsonl`.
    ///
    /// Telemetry only records finished sessions, so the seeded total lands in both the live and
    /// the finished counters: a restarted daemon keeps enforcing the budget it had before.
    pub fn seed_from_telemetry(
        files: &[PathBuf],
        caps: CostCaps,
        token_budget: Option<u64>,
    ) -> Self {
        use std::io::BufRead;

        let ledger = Self::new(caps, token_budget);
        let today = Utc::now().date_naive().to_string();
        let mut tokens = 0u64;
        for path in files {
            let Ok(file) = std::fs::File::open(path) else {
                continue;
            };
            for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                let ended_today = value
                    .get("endedAt")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|ended| ended.starts_with(&today));
                if !ended_today {
                    continue;
                }
                let field = |name: &str| {
                    value
                        .get("tokens")
                        .and_then(|tokens| tokens.get(name))
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0)
                };
                tokens = tokens.saturating_add(field("input") + field("output"));
            }
        }
        if tokens > 0 {
            let mut state = ledger.state();
            state.spent.tokens = tokens;
            state.finished.tokens = tokens;
        }
        ledger
    }

    fn state(&self) -> MutexGuard<'_, LedgerState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Returns the configured USD ceilings.
    pub fn caps(&self) -> CostCaps {
        self.caps
    }

    /// Returns the configured daily token budget.
    pub fn token_budget(&self) -> Option<u64> {
        self.token_budget
    }

    /// Tokens spent today, including turns still running.
    pub fn daily_tokens(&self) -> u64 {
        let mut state = self.state();
        state.roll();
        state.spent.tokens
    }

    /// Estimated USD spent today.
    pub fn daily_usd(&self) -> f64 {
        let mut state = self.state();
        state.roll();
        state.spent.usd
    }

    /// Tokens recorded for one session so far.
    pub fn session_tokens(&self, session_id: &str) -> u64 {
        let mut state = self.state();
        state.roll();
        state
            .sessions
            .get(session_id)
            .map(|entry| entry.tally.tokens)
            .unwrap_or(0)
    }

    /// Estimated USD recorded for one session so far.
    pub fn session_usd(&self, session_id: &str) -> f64 {
        let mut state = self.state();
        state.roll();
        state
            .sessions
            .get(session_id)
            .map(|entry| entry.tally.usd)
            .unwrap_or(0.0)
    }

    /// Estimated USD recorded for one batch so far.
    pub fn batch_usd(&self, batch_id: &str) -> f64 {
        let mut state = self.state();
        state.roll();
        state
            .batches
            .get(batch_id)
            .map(|entry| entry.tally.usd)
            .unwrap_or(0.0)
    }

    /// Snapshot of every batch seen today, ordered by id.
    pub fn batch_status(&self) -> Vec<BatchSpend> {
        let mut state = self.state();
        state.roll();
        state
            .batches
            .iter()
            .map(|(batch_id, entry)| BatchSpend {
                batch_id: batch_id.clone(),
                sessions: entry.sessions,
                running: entry.running,
                tokens: entry.tally.tokens,
                usd: entry.tally.usd,
            })
            .collect()
    }

    /// Decides whether one more bee fits in `budget` while `running` bees are still spending.
    ///
    /// Tokens are only known once a bee finishes, so each running bee and the new one are charged
    /// the average of today's finished bees. Before any bee finished the estimate is zero, so the
    /// first wave is admitted on the finished total alone; the budget is a ceiling on admission.
    pub fn admit(&self, budget: u64, running: usize) -> Admission {
        let mut state = self.state();
        state.roll();
        let used = state.finished.tokens;
        let average = state
            .finished
            .tokens
            .checked_div(state.finished_sessions)
            .unwrap_or(0);
        let reserved = average.saturating_mul(running as u64 + 1);
        if used >= budget || used.saturating_add(reserved) > budget {
            Admission::Refuse { used, reserved }
        } else {
            Admission::Admit
        }
    }

    /// Records one completed turn and returns the USD it added.
    pub fn record_turn(
        &self,
        session_id: &str,
        batch_id: Option<&str>,
        usage: LlmUsage,
        pricing: Option<&LlmPricing>,
    ) -> f64 {
        let tokens = usage.input.saturating_add(usage.output);
        let usd = pricing
            .map(|pricing| {
                pricing.estimate_usd(
                    usage.input,
                    usage.cache_read,
                    usage.cache_write,
                    usage.output,
                )
            })
            .unwrap_or(0.0);
        let mut state = self.state();
        state.roll();
        state.spent.add(tokens, usd);
        let is_new = !state.sessions.contains_key(session_id);
        let entry = state
            .sessions
            .entry(session_id.to_string())
            .or_insert_with(|| SessionSpend {
                batch_id: batch_id.map(str::to_string),
                tally: Tally::default(),
            });
        if entry.batch_id.is_none() {
            entry.batch_id = batch_id.map(str::to_string);
        }
        entry.tally.add(tokens, usd);
        if let Some(batch_id) = batch_id {
            let batch = state.batches.entry(batch_id.to_string()).or_default();
            batch.tally.add(tokens, usd);
            if is_new {
                batch.sessions = batch.sessions.saturating_add(1);
                batch.running = batch.running.saturating_add(1);
            }
        }
        usd
    }

    /// Settles one finished session: adds whatever the runner did not report per turn, folds the
    /// total into the finished counters used by admission, and releases its running slot.
    ///
    /// `tokens` is the session's final input + output count and `usd` its final estimated cost.
    pub fn settle(&self, session_id: &str, tokens: u64, usd: f64) {
        let mut state = self.state();
        state.roll();
        let entry = state.sessions.remove(session_id);
        state.breached.remove(session_id);
        let recorded = entry.as_ref().map(|entry| entry.tally).unwrap_or_default();
        let delta_tokens = tokens.saturating_sub(recorded.tokens);
        let delta_usd = (usd - recorded.usd).max(0.0);
        state.spent.add(delta_tokens, delta_usd);
        state.finished.add(tokens, usd.max(recorded.usd));
        state.finished_sessions = state.finished_sessions.saturating_add(1);
        if let Some(batch_id) = entry.and_then(|entry| entry.batch_id) {
            let batch = state.batches.entry(batch_id).or_default();
            batch.tally.add(delta_tokens, delta_usd);
            batch.running = batch.running.saturating_sub(1);
        }
    }

    /// Checks every ceiling for one session, latching so each session reports at most once.
    ///
    /// A `None` price only leaves the USD ceilings unevaluated; the daily token budget still
    /// applies, which is the fallback that keeps an unpriced endpoint bounded.
    pub fn breach(&self, session_id: &str) -> Option<BudgetBreach> {
        let mut state = self.state();
        state.roll();
        if state.breached.contains(session_id) {
            return None;
        }
        let entry = state.sessions.get(session_id);
        let session_usd = entry.map(|entry| entry.tally.usd).unwrap_or(0.0);
        let batch = entry.and_then(|entry| entry.batch_id.clone());
        let batch_usd = batch
            .as_deref()
            .and_then(|batch_id| state.batches.get(batch_id))
            .map(|entry| entry.tally.usd)
            .unwrap_or(0.0);
        let daily_usd = state.spent.usd;
        let daily_tokens = state.spent.tokens;

        let breach = self
            .caps
            .session_usd
            .filter(|cap| session_usd >= *cap)
            .map(|cap_usd| BudgetBreach::Session {
                spent_usd: session_usd,
                cap_usd,
            })
            .or_else(|| {
                let batch_id = batch.clone()?;
                let cap_usd = self.caps.batch_usd.filter(|cap| batch_usd >= *cap)?;
                Some(BudgetBreach::Batch {
                    batch_id,
                    spent_usd: batch_usd,
                    cap_usd,
                })
            })
            .or_else(|| {
                self.caps
                    .daily_usd
                    .filter(|cap| daily_usd >= *cap)
                    .map(|cap_usd| BudgetBreach::Daily {
                        spent_usd: daily_usd,
                        cap_usd,
                    })
            })
            .or_else(|| {
                self.token_budget
                    .filter(|cap| daily_tokens >= *cap)
                    .map(|cap| BudgetBreach::DailyTokens {
                        spent: daily_tokens,
                        cap,
                    })
            });
        if breach.is_some() {
            state.breached.insert(session_id.to_string());
        }
        breach
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, output: u64) -> LlmUsage {
        LlmUsage {
            input,
            output,
            ..LlmUsage::default()
        }
    }

    fn priced() -> LlmPricing {
        LlmPricing {
            input_per_mtok: 1000.0,
            output_per_mtok: 2000.0,
            cache_read_per_mtok: None,
            cache_write_per_mtok: None,
        }
    }

    #[test]
    fn turns_accumulate_per_session_batch_and_day() {
        let ledger = CostLedger::default();
        let pricing = priced();
        // 1000 input at $1000/Mtok is $1; 500 output at $2000/Mtok is $1.
        let first = ledger.record_turn("s1", Some("b1"), usage(1_000, 500), Some(&pricing));
        assert!((first - 2.0).abs() < 1e-9);
        ledger.record_turn("s2", Some("b1"), usage(1_000, 0), Some(&pricing));

        assert!((ledger.session_usd("s1") - 2.0).abs() < 1e-9);
        assert!((ledger.batch_usd("b1") - 3.0).abs() < 1e-9);
        assert!((ledger.daily_usd() - 3.0).abs() < 1e-9);
        assert_eq!(ledger.daily_tokens(), 2_500);

        let batches = ledger.batch_status();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].sessions, 2);
        assert_eq!(batches[0].running, 2);

        ledger.settle("s1", 1_500, 2.0);
        assert_eq!(ledger.batch_status()[0].running, 1);
        // The settled total is already recorded, so nothing is counted twice.
        assert_eq!(ledger.daily_tokens(), 2_500);
    }

    #[test]
    fn a_runner_that_never_reported_turns_is_settled_once() {
        let ledger = CostLedger::default();
        ledger.settle("mock", 400, 0.0);
        assert_eq!(ledger.daily_tokens(), 400);
        // Admission now knows one finished session averaging 400 tokens: a single bee reserves
        // 800 (running one + the new one), which still fits, while two running bees do not.
        assert_eq!(ledger.admit(1_000, 0), Admission::Admit);
        assert_eq!(
            ledger.admit(1_000, 1),
            Admission::Refuse {
                used: 400,
                reserved: 800
            }
        );
    }

    #[test]
    fn admission_still_estimates_from_finished_sessions_only() {
        let ledger = CostLedger::default();
        assert_eq!(ledger.admit(1_000, 20), Admission::Admit);
        ledger.settle("a", 100, 0.0);
        ledger.settle("b", 300, 0.0);
        assert_eq!(ledger.admit(1_000, 2), Admission::Admit);
        assert_eq!(
            ledger.admit(1_000, 3),
            Admission::Refuse {
                used: 400,
                reserved: 800
            }
        );
        // Live turns do not move the admission estimate.
        ledger.record_turn("c", None, usage(10_000, 0), None);
        assert_eq!(ledger.admit(1_000, 2), Admission::Admit);
    }

    #[test]
    fn each_ceiling_latches_once_per_session() {
        let caps = CostCaps {
            session_usd: Some(1.0),
            batch_usd: None,
            daily_usd: None,
        };
        let ledger = CostLedger::new(caps, None);
        ledger.record_turn("s", Some("b"), usage(1_000, 0), Some(&priced()));
        assert!(matches!(
            ledger.breach("s"),
            Some(BudgetBreach::Session { .. })
        ));
        assert_eq!(ledger.breach("s"), None, "one latch per session");
        // Another session of the same batch still reports the shared ceilings.
        ledger.record_turn("t", Some("b"), usage(1_000, 0), Some(&priced()));
        assert!(ledger.breach("t").is_some());
    }

    #[test]
    fn batch_and_daily_ceilings_apply_across_sessions() {
        let caps = CostCaps {
            session_usd: None,
            batch_usd: Some(1.5),
            daily_usd: None,
        };
        let ledger = CostLedger::new(caps, None);
        ledger.record_turn("a", Some("b"), usage(1_000, 0), Some(&priced()));
        assert!(ledger.breach("a").is_none());
        ledger.record_turn("b", Some("b"), usage(1_000, 0), Some(&priced()));
        assert!(matches!(
            ledger.breach("b"),
            Some(BudgetBreach::Batch { .. })
        ));

        let daily = CostLedger::new(
            CostCaps {
                session_usd: None,
                batch_usd: None,
                daily_usd: Some(1.0),
            },
            None,
        );
        daily.record_turn("a", Some("b1"), usage(1_000, 0), Some(&priced()));
        daily.record_turn("b", Some("b2"), usage(1_000, 0), Some(&priced()));
        assert!(matches!(
            daily.breach("b"),
            Some(BudgetBreach::Daily { .. })
        ));
    }

    #[test]
    fn without_a_price_the_token_budget_is_the_fallback() {
        let ledger = CostLedger::new(CostCaps::default(), Some(1_000));
        ledger.record_turn("s", None, usage(600, 500), None);
        assert_eq!(ledger.daily_usd(), 0.0);
        assert_eq!(
            ledger.breach("s"),
            Some(BudgetBreach::DailyTokens {
                spent: 1_100,
                cap: 1_000
            })
        );
    }

    #[test]
    fn seed_from_telemetry_only_counts_today() {
        let dir = std::env::temp_dir().join(format!("cost-seed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("telemetry.jsonl");
        let today = Utc::now().date_naive();
        let lines = [
            format!(
                "{{\"endedAt\":\"{}T10:00:00Z\",\"tokens\":{{\"input\":40,\"output\":30}}}}\n",
                today
            ),
            "{\"endedAt\":\"2000-01-01T10:00:00Z\",\"tokens\":{\"input\":9,\"output\":9}}\n"
                .to_string(),
        ];
        std::fs::write(&path, lines.concat()).expect("write");
        let ledger = CostLedger::seed_from_telemetry(&[path], CostCaps::default(), None);
        assert_eq!(ledger.daily_tokens(), 70);
        let _ = std::fs::remove_dir_all(dir);
    }
}
