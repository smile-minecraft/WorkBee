//! Standard ACP session configuration options (`session/set_config_option`).
//!
//! Generic ACP clients can switch a session's `readOnly` switch, `budget`, and `allowPublishPr`
//! through the standard configuration surface instead of WorkBee's `_meta.workbee` extension.
//! `readOnly` is only advertised when the launch does not require read-only sessions, the
//! deprecated `profile` option is still accepted so existing clients keep working, and every
//! change is re-validated by the same resolver as `session/new`, so this surface can never grant
//! more than the launch flags allow.

use agent_client_protocol::v1::schema::{
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigSelectOption,
};
use workbee_core::{Budget, PolicyProfile};

use crate::error::AcpError;
use crate::options::{AcpDefaults, ResolvedSession};
use crate::state::ConfigChange;

/// Config option id for the unified read-only switch.
pub const READ_ONLY_OPTION: &str = "readOnly";
/// Deprecated config option id that selected the policy profile; still accepted.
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
    let budgets = Budget::ALL
        .into_iter()
        .map(|budget| {
            SessionConfigSelectOption::new(budget.as_str(), budget_label(budget))
                .description(budget_description(budget).to_string())
        })
        .collect::<Vec<_>>();

    let mut options = Vec::new();
    if defaults.read_only_option_exposed() {
        options.push(
            SessionConfigOption::boolean(READ_ONLY_OPTION, "Read-only mode", resolved.read_only)
                .description(
                    "Read-only sessions cannot write files, create a worktree, publish a PR, or \
                     call a mutating upstream MCP tool. The launch flags and config.toml always \
                     win."
                        .to_string(),
                )
                .category(SessionConfigOptionCategory::Mode),
        );
    }
    options.push(
        SessionConfigOption::select(BUDGET_OPTION, "Budget", resolved.budget.as_str(), budgets)
            .description(
                "Execution budget preset; always clamped to the local config.toml ceilings."
                    .to_string(),
            ),
    );
    options.push(
        SessionConfigOption::boolean(
            ALLOW_PUBLISH_PR_OPTION,
            "Allow publishing a PR",
            resolved.allow_publish_pr,
        )
        .description(
            "Whether a read-write bee may commit, push, and open a PR itself. Off leaves a clean \
             branch for the orchestrator to integrate; a read-only session can never publish, \
             and the [permissions] allow_publish_pr ceiling in config.toml always wins."
                .to_string(),
        ),
    );
    options
}

/// Parses a `session/set_config_option` request into a typed change.
pub fn parse_config_change(
    config_id: &str,
    value: &SessionConfigOptionValue,
) -> Result<ConfigChange, AcpError> {
    if config_id == ALLOW_PUBLISH_PR_OPTION || config_id == READ_ONLY_OPTION {
        let parsed = match value {
            SessionConfigOptionValue::Boolean { value } => *value,
            SessionConfigOptionValue::ValueId { value } => match value.0.as_ref() {
                "true" => true,
                "false" => false,
                other => {
                    return Err(AcpError::Options(format!(
                        "config option '{config_id}' takes a boolean, not '{other}'"
                    )));
                }
            },
            _ => {
                return Err(AcpError::Options(format!(
                    "config option '{config_id}' takes a boolean"
                )));
            }
        };
        return Ok(if config_id == READ_ONLY_OPTION {
            ConfigChange::ReadOnly(parsed)
        } else {
            ConfigChange::AllowPublishPr(parsed)
        });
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
            "unknown config option '{other}'; this agent supports '{READ_ONLY_OPTION}', \
             '{BUDGET_OPTION}' and '{ALLOW_PUBLISH_PR_OPTION}' (plus the deprecated \
             '{PROFILE_OPTION}')"
        ))),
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
            (READ_ONLY_OPTION, SessionConfigOptionValue::from("maybe")),
        ] {
            assert!(parse_config_change(id, &value).is_err(), "{id} {value:?}");
        }
    }

    #[test]
    fn read_only_switch_parses_and_the_profile_option_still_works() {
        for flag in [true, false] {
            assert_eq!(
                parse_config_change(READ_ONLY_OPTION, &SessionConfigOptionValue::boolean(flag))
                    .expect("readOnly"),
                ConfigChange::ReadOnly(flag)
            );
            // Clients that only know the string form keep working too.
            assert_eq!(
                parse_config_change(READ_ONLY_OPTION, &SessionConfigOptionValue::from(flag))
                    .expect("readOnly as value id"),
                ConfigChange::ReadOnly(flag)
            );
        }

        // The deprecated `profile` option is still accepted and selects the same switch.
        assert_eq!(
            parse_config_change(PROFILE_OPTION, &"scout".into()).expect("profile"),
            ConfigChange::Profile(PolicyProfile::Scout)
        );
        assert_eq!(
            parse_config_change(PROFILE_OPTION, &"verifier".into()).expect("profile"),
            ConfigChange::Profile(PolicyProfile::Verifier)
        );

        let rejected =
            parse_config_change(READ_ONLY_OPTION, &SessionConfigOptionValue::boolean(false))
                .expect("readOnly false parses");
        assert_ne!(rejected, ConfigChange::ReadOnly(true));
    }

    fn session_fixture(read_only: bool) -> ResolvedSession {
        ResolvedSession {
            cwd: std::path::PathBuf::from("/tmp"),
            read_only,
            profile: PolicyProfile::from_read_only(read_only),
            budget: Budget::Standard,
            scope_paths: Vec::new(),
            model: None,
            project_id: None,
            work_id: None,
            tags: Default::default(),
            skills: Vec::new(),
            use_worktree: false,
            keep_worktree: false,
            allow_publish_pr: false,
            branch_name: None,
            max_steps: 8,
            timeout_secs: 60,
            max_context_tokens: 4_000,
            clamped: Vec::new(),
            ignored_directives: Vec::new(),
            mcp_servers: 0,
            system_prompt_append: None,
            additional_directories: Vec::new(),
        }
    }

    #[test]
    fn config_options_advertise_read_only_unless_it_is_required() {
        let open = AcpDefaults::new(workbee_core::AcpConfig {
            default_read_only: false,
            require_read_only: false,
            scope_to_cwd: false,
            ..workbee_core::AcpConfig::default()
        })
        .expect("defaults");
        let options = session_config_options(&session_fixture(false), &open);
        let read_only = options
            .iter()
            .find(|option| option.id.0.as_ref() == READ_ONLY_OPTION)
            .expect("readOnly is advertised");
        assert!(
            format!("{read_only:?}").contains("readOnly"),
            "{read_only:?}"
        );
        assert!(format!("{read_only:?}").contains("false"), "{read_only:?}");
        assert!(
            options
                .iter()
                .any(|option| option.id.0.as_ref() == BUDGET_OPTION)
        );
        assert!(
            options
                .iter()
                .any(|option| option.id.0.as_ref() == ALLOW_PUBLISH_PR_OPTION)
        );

        let locked = AcpDefaults::new(workbee_core::AcpConfig {
            default_read_only: true,
            require_read_only: true,
            scope_to_cwd: false,
            ..workbee_core::AcpConfig::default()
        })
        .expect("defaults");
        let options = session_config_options(&session_fixture(true), &locked);
        assert!(
            !options
                .iter()
                .any(|option| option.id.0.as_ref() == READ_ONLY_OPTION),
            "a read-only-only agent must not advertise a switch it would refuse"
        );
    }
}
