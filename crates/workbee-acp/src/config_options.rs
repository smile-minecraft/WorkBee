//! Standard ACP session configuration options (`session/set_config_option`).
//!
//! Generic ACP clients can switch a session's `profile` and `budget` through the standard
//! configuration surface instead of WorkBee's `_meta.workbee` extension. The `profile` choices
//! advertised are only those under `--max-profile`, and every change is re-validated by the same
//! resolver as `session/new`, so this surface can never grant more than the launch flags allow.

use agent_client_protocol::v1::schema::{
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigSelectOption,
};
use workbee_core::{Budget, PolicyProfile};

use crate::error::AcpError;
use crate::options::{AcpDefaults, ResolvedSession};
use crate::state::ConfigChange;

/// Config option id that selects the policy profile.
pub const PROFILE_OPTION: &str = "profile";
/// Config option id that selects the execution budget preset.
pub const BUDGET_OPTION: &str = "budget";
/// Config option id that toggles `tools.publishPr` for the session.
pub const ALLOW_PUBLISH_PR_OPTION: &str = "allowPublishPr";

/// Describes the session's configuration options and their current values.
pub fn session_config_options(
    resolved: &ResolvedSession,
    defaults: &AcpDefaults,
) -> Vec<SessionConfigOption> {
    let profiles = defaults
        .allowed_profiles()
        .into_iter()
        .map(|profile| {
            SessionConfigSelectOption::new(profile.as_str(), profile_label(profile))
                .description(profile_description(profile).to_string())
        })
        .collect::<Vec<_>>();
    let budgets = Budget::ALL
        .into_iter()
        .map(|budget| {
            SessionConfigSelectOption::new(budget.as_str(), budget_label(budget))
                .description(budget_description(budget).to_string())
        })
        .collect::<Vec<_>>();

    vec![
        SessionConfigOption::select(
            PROFILE_OPTION,
            "Profile",
            resolved.profile.as_str(),
            profiles,
        )
        .description(format!(
            "Permission profile for the next turn (up to '{}').",
            defaults.max_profile().as_str()
        ))
        .category(SessionConfigOptionCategory::Mode),
        SessionConfigOption::select(BUDGET_OPTION, "Budget", resolved.budget.as_str(), budgets)
            .description(
                "Execution budget preset; always clamped to the local config.toml ceilings."
                    .to_string(),
            ),
        SessionConfigOption::boolean(
            ALLOW_PUBLISH_PR_OPTION,
            "Allow publishing a PR",
            resolved.allow_publish_pr,
        )
        .description(
            "Whether an editor bee may commit, push, and open a PR itself. Off leaves a clean \
             branch for the orchestrator to integrate; the [permissions] allow_publish_pr \
             ceiling in config.toml always wins."
                .to_string(),
        ),
    ]
}

/// Parses a `session/set_config_option` request into a typed change.
pub fn parse_config_change(
    config_id: &str,
    value: &SessionConfigOptionValue,
) -> Result<ConfigChange, AcpError> {
    if config_id == ALLOW_PUBLISH_PR_OPTION {
        return match value {
            SessionConfigOptionValue::Boolean { value } => Ok(ConfigChange::AllowPublishPr(*value)),
            SessionConfigOptionValue::ValueId { value } => match value.0.as_ref() {
                "true" => Ok(ConfigChange::AllowPublishPr(true)),
                "false" => Ok(ConfigChange::AllowPublishPr(false)),
                other => Err(AcpError::Options(format!(
                    "config option '{ALLOW_PUBLISH_PR_OPTION}' takes a boolean, not '{other}'"
                ))),
            },
            _ => Err(AcpError::Options(format!(
                "config option '{ALLOW_PUBLISH_PR_OPTION}' takes a boolean"
            ))),
        };
    }
    let raw = match value {
        SessionConfigOptionValue::ValueId { value } => value.0.as_ref(),
        _ => {
            return Err(AcpError::Options(format!(
                "config option '{config_id}' takes one of its listed values, not a boolean"
            )));
        }
    };
    match config_id {
        PROFILE_OPTION => PolicyProfile::ALL
            .into_iter()
            .find(|profile| profile.as_str() == raw)
            .map(ConfigChange::Profile)
            .ok_or_else(|| {
                AcpError::Options(format!(
                    "unknown profile '{raw}'; expected scout, verifier or editor"
                ))
            }),
        BUDGET_OPTION => raw
            .parse::<Budget>()
            .map(ConfigChange::Budget)
            .map_err(|err| AcpError::Options(err.to_string())),
        other => Err(AcpError::Options(format!(
            "unknown config option '{other}'; this agent supports '{PROFILE_OPTION}', \
             '{BUDGET_OPTION}' and '{ALLOW_PUBLISH_PR_OPTION}'"
        ))),
    }
}

fn profile_label(profile: PolicyProfile) -> &'static str {
    match profile {
        PolicyProfile::Scout => "Scout (read-only)",
        PolicyProfile::Verifier => "Verifier (read-only + checks)",
        PolicyProfile::Editor => "Editor (isolated worktree writes)",
    }
}

fn profile_description(profile: PolicyProfile) -> &'static str {
    match profile {
        PolicyProfile::Scout => "Reads the workspace and runs only fixed read-only presets.",
        PolicyProfile::Verifier => {
            "Reads the workspace and runs the verification presets allowed by config.toml."
        }
        PolicyProfile::Editor => {
            "Writes inside scopePaths in an isolated git worktree with config.toml presets."
        }
    }
}

fn budget_label(budget: Budget) -> &'static str {
    match budget {
        Budget::Quick => "Quick",
        Budget::Standard => "Standard",
        Budget::Deep => "Deep",
    }
}

fn budget_description(budget: Budget) -> &'static str {
    match budget {
        Budget::Quick => "About a third of the configured step, time and context ceilings.",
        Budget::Standard => "About two thirds of the configured step, time and context ceilings.",
        Budget::Deep => "The full configured step, time and context ceilings.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_parse_into_typed_changes() {
        assert_eq!(
            parse_config_change(PROFILE_OPTION, &"editor".into()).expect("profile"),
            ConfigChange::Profile(PolicyProfile::Editor)
        );
        assert_eq!(
            parse_config_change(BUDGET_OPTION, &"quick".into()).expect("budget"),
            ConfigChange::Budget(Budget::Quick)
        );
        assert_eq!(
            parse_config_change(
                ALLOW_PUBLISH_PR_OPTION,
                &SessionConfigOptionValue::boolean(false)
            )
            .expect("allowPublishPr"),
            ConfigChange::AllowPublishPr(false)
        );
        assert_eq!(
            parse_config_change(
                ALLOW_PUBLISH_PR_OPTION,
                &SessionConfigOptionValue::boolean(true)
            )
            .expect("allowPublishPr"),
            ConfigChange::AllowPublishPr(true)
        );
        for (id, value) in [
            (PROFILE_OPTION, SessionConfigOptionValue::from("admin")),
            (BUDGET_OPTION, SessionConfigOptionValue::from("huge")),
            ("model", SessionConfigOptionValue::from("x")),
            (PROFILE_OPTION, SessionConfigOptionValue::from(true)),
        ] {
            assert!(parse_config_change(id, &value).is_err(), "{id} {value:?}");
        }
    }
}
