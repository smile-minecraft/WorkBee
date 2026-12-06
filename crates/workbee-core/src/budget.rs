//! Execution budget presets (`quick` / `standard` / `deep`) and their resolved limits.
//!
//! Each budget scales a [`PolicyProfile`] ceiling to `1/3` (`quick`, with a minimum step floor of
//! 8 when the ceiling allows so quick runs do not immediately hit `max_steps`), `2/3` (`standard`),
//! or the full ceiling (`deep`). `config.toml` `[budgets.<name>]` entries may replace individual
//! values with absolute numbers, but every resolved value is still clamped to the `[limits]`
//! ceiling for the active profile.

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
/// `0` is rejected while loading configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetOverride {
    pub max_steps: Option<u32>,
    pub timeout_secs: Option<u64>,
    pub max_context_tokens: Option<usize>,
}

impl BudgetOverride {
    /// Returns the name of the first field explicitly set to `0`, if any.
    pub(crate) fn zero_field(&self) -> Option<&'static str> {
        if self.max_steps == Some(0) {
            Some("max_steps")
        } else if self.timeout_secs == Some(0) {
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
    /// `max_context_tokens`. Built-in values scale that ceiling to `1/3` (`quick`, with a floor
    /// of 8 steps when the ceiling is at least 8), `2/3` (`standard`), or the full ceiling
    /// (`deep`), rounding up and never dropping below `1`. A matching `[budgets.<name>]` override
    /// replaces the built-in value for that field and is clamped to the ceiling.
    pub fn budget_limits(&self, profile: PolicyProfile, budget: Budget) -> BudgetLimits {
        let ceiling = BudgetLimits {
            max_steps: self.limits.max_steps_for(profile),
            timeout_secs: self.limits.default_timeout_secs,
            max_context_tokens: self.limits.max_context_tokens,
        };
        let overrides = self.budgets.for_budget(budget);
        let max_steps = resolve_steps(ceiling.max_steps, budget, overrides.max_steps);
        BudgetLimits {
            max_steps,
            timeout_secs: resolve(ceiling.timeout_secs, budget, overrides.timeout_secs),
            max_context_tokens: resolve(
                ceiling.max_context_tokens,
                budget,
                overrides.max_context_tokens,
            ),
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

fn resolve_steps(ceiling: u32, budget: Budget, requested: Option<u32>) -> u32 {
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
    requested.unwrap_or(builtin).max(1).min(cap)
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
                scout_max_steps,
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

        let scout = PolicyProfile::Scout;
        assert_eq!(
            cfg.budget_limits(scout, Budget::Quick),
            BudgetLimits {
                max_steps: 8,
                timeout_secs: 200,
                max_context_tokens: 42_667,
            }
        );
        assert_eq!(
            cfg.budget_limits(scout, Budget::Standard),
            BudgetLimits {
                max_steps: 16,
                timeout_secs: 400,
                max_context_tokens: 85_334,
            }
        );
        assert_eq!(
            cfg.budget_limits(scout, Budget::Deep),
            BudgetLimits {
                max_steps: 24,
                timeout_secs: 600,
                max_context_tokens: 128_000,
            }
        );

        let editor = PolicyProfile::Editor;
        assert_eq!(cfg.budget_limits(editor, Budget::Quick).max_steps, 16);
        assert_eq!(cfg.budget_limits(editor, Budget::Standard).max_steps, 32);
        assert_eq!(cfg.budget_limits(editor, Budget::Deep).max_steps, 48);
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
    fn builtin_budgets_never_drop_below_one() {
        let cfg = limits_config(0, 0, 0, 0);
        for profile in PolicyProfile::ALL {
            for budget in Budget::ALL {
                assert_eq!(
                    cfg.budget_limits(profile, budget),
                    BudgetLimits {
                        max_steps: 1,
                        timeout_secs: 1,
                        max_context_tokens: 1,
                    },
                    "{profile:?}/{budget:?} must stay at 1"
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
                max_steps: 32,
                timeout_secs: 400,
                max_context_tokens: 85_334,
            }
        );

        cfg.budgets.deep.max_steps = Some(1_000);
        cfg.budgets.deep.timeout_secs = Some(99_999);
        cfg.budgets.deep.max_context_tokens = Some(1_000_000);
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Scout, Budget::Deep),
            BudgetLimits {
                max_steps: 24,
                timeout_secs: 600,
                max_context_tokens: 128_000,
            }
        );
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Deep),
            BudgetLimits {
                max_steps: 48,
                timeout_secs: 600,
                max_context_tokens: 128_000,
            }
        );
    }

    #[test]
    fn zero_overrides_are_rejected_and_defensively_treated_as_one() {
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

        let mut cfg = WorkbeeConfig::default();
        cfg.budgets.quick.max_steps = Some(0);
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Quick)
                .max_steps,
            1
        );
    }
}
