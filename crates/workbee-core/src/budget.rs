//! Execution budget presets (`quick` / `standard` / `deep`) and their resolved limits.
//!
//! Each budget scales a [`PolicyProfile`] ceiling to `1/3` (`quick`, with a minimum step floor of
//! 8 when the ceiling allows so quick runs do not immediately hit `max_steps`), `2/3` (`standard`),
//! or the full ceiling (`deep`). `config.toml` `[budgets.<name>]` entries may replace individual
//! values with absolute numbers, but every resolved value is still clamped to the `[limits]`
//! ceiling for the active profile.
//!
//! Context tokens are deliberately *not* scaled by default (`[budgets].scale_context_tokens =
//! false`): an operator who sets `[limits].max_context_tokens = 300_000` (or a per-profile window
//! under `[llm.profiles.<profile>].max_context_tokens`) intends the model's real window, and a
//! `quick`/`standard` budget must not silently shrink it to a third or two thirds of it.

use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::PolicyProfile;
use crate::config::WorkbeeConfig;
use crate::error::CoreError;

/// Execution budget preset used to derive [`BudgetLimits`] from a profile ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Budget {
    /// Roughly one third of the profile ceiling (with a practical step floor).
    Quick,
    /// Roughly two thirds of the profile ceiling.
    Standard,
    /// The full profile ceiling, matching pre-budget behaviour.
    #[default]
    Deep,
}

impl Budget {
    /// All budgets from the smallest to the largest.
    pub const ALL: [Budget; 3] = [Budget::Quick, Budget::Standard, Budget::Deep];

    /// Returns the canonical name used in `config.toml` (`[budgets.<name>]`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Budget::Quick => "quick",
            Budget::Standard => "standard",
            Budget::Deep => "deep",
        }
    }
}

impl FromStr for Budget {
    type Err = CoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "quick" => Ok(Budget::Quick),
            "standard" => Ok(Budget::Standard),
            "deep" => Ok(Budget::Deep),
            _ => Err(CoreError::Config(format!(
                "unknown budget '{raw}'; expected one of: {}",
                Budget::ALL.map(Budget::as_str).join(", ")
            ))),
        }
    }
}

/// Effective resource limits for a single session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetLimits {
    pub max_steps: u32,
    pub timeout_secs: u64,
    pub max_context_tokens: usize,
}

/// Absolute replacements for the built-in values of one budget (`[budgets.<name>]`).
///
/// Unset fields keep their built-in value. Set fields are clamped to the `[limits]` ceiling, and
/// `timeout_secs`/`max_context_tokens` reject `0` while loading configuration. `max_steps = 0`
/// (or `"unlimited"`) is valid and removes the step ceiling for that budget.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetOverride {
    #[serde(deserialize_with = "crate::config::deserialize_max_steps_option")]
    pub max_steps: Option<u32>,
    pub timeout_secs: Option<u64>,
    pub max_context_tokens: Option<usize>,
}

impl BudgetOverride {
    /// Returns the name of the first field explicitly set to `0`, if any.
    pub(crate) fn zero_field(&self) -> Option<&'static str> {
        if self.timeout_secs == Some(0) {
            Some("timeout_secs")
        } else if self.max_context_tokens == Some(0) {
            Some("max_context_tokens")
        } else {
            None
        }
    }
}

/// Per-budget overrides (`[budgets]`). Defaults to all-empty.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetsConfig {
    pub quick: BudgetOverride,
    pub standard: BudgetOverride,
    pub deep: BudgetOverride,
    /// Scale `max_context_tokens` with the budget (`1/3` for `quick`, `2/3` for `standard`).
    ///
    /// Off by default: a context window is a property of the model, not of how much effort a
    /// caller asks for, so `quick`/`standard` keep the full `[limits].max_context_tokens` unless
    /// this is turned on. An explicit `[budgets.<name>].max_context_tokens` always applies.
    pub scale_context_tokens: bool,
}

impl BudgetsConfig {
    /// Returns the override block for `budget`.
    pub fn for_budget(&self, budget: Budget) -> &BudgetOverride {
        match budget {
            Budget::Quick => &self.quick,
            Budget::Standard => &self.standard,
            Budget::Deep => &self.deep,
        }
    }

    /// Rejects `0` overrides, which are treated as invalid configuration.
    pub(crate) fn validate(&self) -> Result<(), CoreError> {
        for budget in Budget::ALL {
            if let Some(field) = self.for_budget(budget).zero_field() {
                return Err(CoreError::Config(format!(
                    "[budgets.{}].{field} must be greater than 0",
                    budget.as_str()
                )));
            }
        }
        Ok(())
    }
}

/// Minimum step floor for `quick` when the configured ceiling is at least this large.
const QUICK_MIN_STEPS_FLOOR: u32 = 8;

impl WorkbeeConfig {
    /// Resolves the effective [`BudgetLimits`] for `profile` at `budget`.
    ///
    /// The ceiling comes from `[limits]`: `max_steps_for(profile)`, `default_timeout_secs`, and
    /// the effective context ceiling (`[llm.profiles.<profile>].max_context_tokens` when set,
    /// otherwise `[limits].max_context_tokens`). Built-in values scale the step and timeout
    /// ceilings to `1/3` (`quick`, with a floor of 8 steps when the ceiling is at least 8),
    /// `2/3` (`standard`), or the full ceiling (`deep`), rounding up and never dropping below
    /// `1`. Context tokens keep the full ceiling unless `[budgets].scale_context_tokens` is on.
    /// An unlimited step ceiling stays unlimited in every budget; a matching
    /// `[budgets.<name>]` override replaces the built-in value for that field and is clamped to
    /// the ceiling.
    pub fn budget_limits(&self, profile: PolicyProfile, budget: Budget) -> BudgetLimits {
        self.budget_limits_with_context_ceiling(
            profile,
            budget,
            self.context_token_ceiling(profile),
        )
    }

    /// [`Self::budget_limits`] with an explicit context ceiling.
    ///
    /// Used when a launch flag (`--max-context-tokens`) or a client request raises the ceiling
    /// above `[limits].max_context_tokens`: the budget must then be derived from that ceiling
    /// instead of silently clamping back down to the configured one.
    pub fn budget_limits_with_context_ceiling(
        &self,
        profile: PolicyProfile,
        budget: Budget,
        context_ceiling: usize,
    ) -> BudgetLimits {
        let ceiling = BudgetLimits {
            max_steps: self.limits.max_steps_for(profile),
            timeout_secs: self.limits.default_timeout_secs,
            max_context_tokens: context_ceiling.max(1),
        };
        let overrides = self.budgets.for_budget(budget);
        BudgetLimits {
            max_steps: resolve_steps(ceiling.max_steps, budget, overrides.max_steps),
            timeout_secs: resolve(ceiling.timeout_secs, budget, overrides.timeout_secs),
            max_context_tokens: if self.budgets.scale_context_tokens {
                resolve(
                    ceiling.max_context_tokens,
                    budget,
                    overrides.max_context_tokens,
                )
            } else {
                let cap = ceiling.max_context_tokens.max(1);
                overrides.max_context_tokens.unwrap_or(cap).max(1).min(cap)
            },
        }
    }
}

/// Integer behaviour required to derive one budget value from a profile ceiling.
trait BudgetScalar: Copy + Ord {
    const ONE: Self;

    fn third(self) -> Self;
    fn two_thirds(self) -> Self;
}

impl BudgetScalar for u32 {
    const ONE: Self = 1;

    fn third(self) -> Self {
        self.div_ceil(3)
    }

    fn two_thirds(self) -> Self {
        self.saturating_mul(2).div_ceil(3)
    }
}

impl BudgetScalar for u64 {
    const ONE: Self = 1;

    fn third(self) -> Self {
        self.div_ceil(3)
    }

    fn two_thirds(self) -> Self {
        self.saturating_mul(2).div_ceil(3)
    }
}

impl BudgetScalar for usize {
    const ONE: Self = 1;

    fn third(self) -> Self {
        self.div_ceil(3)
    }

    fn two_thirds(self) -> Self {
        self.saturating_mul(2).div_ceil(3)
    }
}

/// Resolves the step ceiling of one budget.
///
/// `0` is the unlimited marker on both sides. An unlimited `[limits]` ceiling keeps every budget
/// unlimited. An explicit `[budgets.<name>].max_steps` always wins over the derived value (it is an
/// operator decision, including `0` for unlimited); any other explicit value is still capped by a
/// finite ceiling, and the derived values never exceed it either.
fn resolve_steps(ceiling: u32, budget: Budget, requested: Option<u32>) -> u32 {
    if let Some(value) = requested {
        return match ceiling {
            0 => value,
            // The operator asked for a concrete bound; keep it inside the global ceiling.
            ceiling => value.min(ceiling),
        };
    }
    if ceiling == 0 {
        return 0;
    }
    let builtin = match budget {
        Budget::Quick => {
            let scaled = ceiling.third();
            if ceiling >= QUICK_MIN_STEPS_FLOOR {
                scaled.max(QUICK_MIN_STEPS_FLOOR)
            } else {
                scaled
            }
        }
        Budget::Standard => ceiling.two_thirds(),
        Budget::Deep => ceiling,
    };
    let cap = ceiling.max(1);
    builtin.max(1).min(cap)
}

/// Returns the built-in value for `budget` scaled from `ceiling`, or the requested override,
/// kept at `1` or above and never above `ceiling`. Loading configuration already rejects `0`
/// overrides; a directly constructed `Some(0)` is defensively treated as `1`.
fn resolve<T: BudgetScalar>(ceiling: T, budget: Budget, requested: Option<T>) -> T {
    let builtin = match budget {
        Budget::Quick => ceiling.third(),
        Budget::Standard => ceiling.two_thirds(),
        Budget::Deep => ceiling,
    };
    let cap = ceiling.max(T::ONE);
    requested.unwrap_or(builtin).max(T::ONE).min(cap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LimitsConfig;

    fn limits_config(
        default_max_steps: u32,
        scout_max_steps: u32,
        default_timeout_secs: u64,
        max_context_tokens: usize,
    ) -> WorkbeeConfig {
        WorkbeeConfig {
            limits: LimitsConfig {
                default_max_steps,
                scout_max_steps: Some(scout_max_steps),
                default_timeout_secs,
                max_context_tokens,
                ..LimitsConfig::default()
            },
            ..WorkbeeConfig::default()
        }
    }

    #[test]
    fn budget_defaults_to_deep_and_lists_are_ordered() {
        assert_eq!(Budget::default(), Budget::Deep);
        assert_eq!(Budget::ALL, [Budget::Quick, Budget::Standard, Budget::Deep]);
        let names: Vec<&str> = Budget::ALL.iter().map(|budget| budget.as_str()).collect();
        assert_eq!(names, ["quick", "standard", "deep"]);
    }

    #[test]
    fn budget_serializes_to_snake_case_names() {
        let cases = [
            (Budget::Quick, "\"quick\""),
            (Budget::Standard, "\"standard\""),
            (Budget::Deep, "\"deep\""),
        ];
        for (budget, expected) in cases {
            assert_eq!(
                serde_json::to_string(&budget).expect("serialize budget"),
                expected
            );
            let parsed: Budget = serde_json::from_str(expected).expect("deserialize budget");
            assert_eq!(parsed, budget);
        }
    }

    #[test]
    fn budget_from_str_accepts_names_and_rejects_unknown_values() {
        for (raw, expected) in [
            ("quick", Budget::Quick),
            (" standard ", Budget::Standard),
            ("Deep", Budget::Deep),
        ] {
            assert_eq!(raw.parse::<Budget>().expect("valid budget"), expected);
        }

        let err = "turbo".parse::<Budget>().expect_err("unknown budget");
        let message = err.to_string();
        assert!(message.contains("turbo"), "unexpected message: {message}");
        for name in Budget::ALL.map(Budget::as_str) {
            assert!(
                message.contains(name),
                "message must list '{name}': {message}"
            );
        }
    }

    #[test]
    fn builtin_budgets_scale_the_profile_ceiling() {
        let cfg = WorkbeeConfig::default();

        // One step ceiling serves every worker, so both modes derive the same budgets.
        let scout = PolicyProfile::Scout;
        assert_eq!(
            cfg.budget_limits(scout, Budget::Quick),
            BudgetLimits {
                max_steps: 43,
                timeout_secs: 200,
                max_context_tokens: 128_000,
            }
        );
        assert_eq!(
            cfg.budget_limits(scout, Budget::Standard),
            BudgetLimits {
                max_steps: 86,
                timeout_secs: 400,
                max_context_tokens: 128_000,
            }
        );
        assert_eq!(
            cfg.budget_limits(scout, Budget::Deep),
            BudgetLimits {
                max_steps: 128,
                timeout_secs: 600,
                max_context_tokens: 128_000,
            }
        );
        assert_eq!(
            cfg.budget_limits(scout, Budget::Deep),
            cfg.budget_limits(PolicyProfile::Editor, Budget::Deep)
        );

        let editor = PolicyProfile::Editor;
        assert_eq!(cfg.budget_limits(editor, Budget::Quick).max_steps, 43);
        assert_eq!(cfg.budget_limits(editor, Budget::Standard).max_steps, 86);
        assert_eq!(cfg.budget_limits(editor, Budget::Deep).max_steps, 128);
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Verifier, Budget::Standard),
            cfg.budget_limits(editor, Budget::Standard)
        );

        // Quick preserves a practical floor of 8 steps when ceiling >= 8.
        let modest = limits_config(16, 10, 180, 32_000);
        assert_eq!(modest.budget_limits(scout, Budget::Quick).max_steps, 8);
        assert_eq!(modest.budget_limits(editor, Budget::Quick).max_steps, 8);
    }

    #[test]
    fn an_unlimited_ceiling_keeps_every_budget_unlimited() {
        let mut cfg = limits_config(0, 0, 600, 32_000);
        for budget in Budget::ALL {
            assert_eq!(
                cfg.budget_limits(PolicyProfile::Editor, budget).max_steps,
                0,
                "{budget:?} must stay unlimited"
            );
        }
        // A budget may still name its own finite bound.
        cfg.budgets.quick.max_steps = Some(12);
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Quick)
                .max_steps,
            12
        );
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Standard)
                .max_steps,
            0
        );
    }

    #[test]
    fn context_tokens_are_only_scaled_when_the_operator_asks() {
        let mut cfg = limits_config(20, 20, 600, 300_000);
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Quick)
                .max_context_tokens,
            300_000,
            "a quick budget must keep the full window by default"
        );
        cfg.budgets.scale_context_tokens = true;
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Quick)
                .max_context_tokens,
            100_000
        );
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Standard)
                .max_context_tokens,
            200_000
        );
    }

    #[test]
    fn builtin_budgets_never_drop_below_one() {
        let cfg = limits_config(0, 0, 0, 0);
        for profile in PolicyProfile::ALL {
            for budget in Budget::ALL {
                assert_eq!(
                    cfg.budget_limits(profile, budget),
                    BudgetLimits {
                        // `0` steps is the unlimited marker, so it survives every budget.
                        max_steps: 0,
                        timeout_secs: 1,
                        max_context_tokens: 1,
                    },
                    "{profile:?}/{budget:?} must stay unlimited and non-zero"
                );
            }
        }
    }

    #[test]
    fn overrides_apply_but_stay_clamped_to_limits() {
        let mut cfg = WorkbeeConfig::default();
        cfg.budgets.quick.max_steps = Some(2);
        cfg.budgets.quick.timeout_secs = Some(20);
        cfg.budgets.quick.max_context_tokens = Some(1_000);

        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Quick),
            BudgetLimits {
                max_steps: 2,
                timeout_secs: 20,
                max_context_tokens: 1_000,
            }
        );
        // Untouched fields keep their built-in value.
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Standard),
            BudgetLimits {
                max_steps: 86,
                timeout_secs: 400,
                max_context_tokens: 128_000,
            }
        );

        cfg.budgets.deep.max_steps = Some(1_000);
        cfg.budgets.deep.timeout_secs = Some(99_999);
        cfg.budgets.deep.max_context_tokens = Some(1_000_000);
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Scout, Budget::Deep),
            BudgetLimits {
                max_steps: 128,
                timeout_secs: 600,
                max_context_tokens: 128_000,
            }
        );
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Deep),
            BudgetLimits {
                max_steps: 128,
                timeout_secs: 600,
                max_context_tokens: 128_000,
            }
        );
    }

    #[test]
    fn zero_timeout_and_context_overrides_are_rejected() {
        let invalid = BudgetsConfig {
            standard: BudgetOverride {
                timeout_secs: Some(0),
                ..BudgetOverride::default()
            },
            ..BudgetsConfig::default()
        };
        let err = invalid.validate().expect_err("zero override must fail");
        assert!(
            err.to_string().contains("[budgets.standard].timeout_secs"),
            "unexpected message: {err}"
        );

        // `0` steps is the unlimited marker; an explicit operator override is honoured even
        // though the global ceiling is finite (the wall clock still bounds the session).
        let mut cfg = WorkbeeConfig::default();
        cfg.budgets.quick.max_steps = Some(0);
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Quick)
                .max_steps,
            0
        );
    }
}
