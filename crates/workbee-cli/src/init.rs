//! `workbee init`: write `config.toml` and prepare the selected `data_dir`.
//!
//! The command never silently replaces an existing configuration: an existing file is reported and
//! preserved unless `--force` is given, because the file also carries this host's safety ceilings.
//! The `data_dir` is validated through [`StorageLayout::resolve`] *before* anything is created, so
//! an unmounted external volume cannot produce directories on the system disk.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use workbee_core::{
    CoreError, EnvOverrides, MountChecker, StorageLayout, SystemMountChecker, WorkbeeConfig,
    expand_tilde,
};

/// Outcome of a successful `workbee init` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitOutcome {
    /// Path the configuration was written to.
    pub config_path: PathBuf,
    /// `true` when an existing configuration file was replaced by `--force`.
    pub replaced_existing: bool,
    /// `data_dir` the configuration points at.
    pub data_dir: PathBuf,
    /// `true` when `data_dir` fell back to `/tmp/workbee-ephemeral/`.
    pub ephemeral_fallback: bool,
}

/// `[llm]` values given to `workbee init`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LlmSetup {
    /// `[llm] base_url`.
    pub base_url: Option<String>,
    /// `[llm] model`.
    pub model: Option<String>,
    /// `[llm] api_key_env`.
    pub api_key_env: Option<String>,
}

impl LlmSetup {
    /// Asks for missing values on the process terminals.
    fn prompt_missing(self, env: &EnvOverrides) -> std::io::Result<Self> {
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        let mut output = std::io::stderr().lock();
        self.prompt_missing_from(&mut input, &mut output, env)
    }

    /// Asks for missing values from `input`, writing questions to `output`.
    ///
    /// Empty answers keep the defaults; the API key itself is never asked for, only the name
    /// of the variable that holds it.
    fn prompt_missing_from<R: BufRead, W: Write>(
        mut self,
        input: &mut R,
        output: &mut W,
        env: &EnvOverrides,
    ) -> std::io::Result<Self> {
        writeln!(
            output,
            "workbee init: the LLM endpoint bees talk to (OpenAI-compatible /v1 API)."
        )?;
        let mut ask = |question: &str, default: Option<&str>| -> std::io::Result<Option<String>> {
            match default {
                Some(default) => write!(output, "{question} [{default}]: "),
                None => write!(output, "{question}: "),
            }?;
            output.flush()?;
            let mut line = String::new();
            input.read_line(&mut line)?;
            let answer = line.trim();
            Ok(if answer.is_empty() {
                default.map(str::to_string)
            } else {
                Some(answer.to_string())
            })
        };
        if self.base_url.is_none() {
            self.base_url = ask(
                "  base URL, e.g. http://127.0.0.1:4000/v1 (empty to set later)",
                env.llm_base_url.as_deref(),
            )?;
        }
        if self.base_url.is_some() {
            if self.model.is_none() {
                self.model = ask(
                    "  model",
                    Some(
                        env.llm_model
                            .as_deref()
                            .unwrap_or(workbee_core::DEFAULT_LLM_MODEL),
                    ),
                )?;
            }
            if self.api_key_env.is_none() {
                self.api_key_env = ask(
                    "  environment variable holding the API key",
                    Some(workbee_core::ENV_WORKBEE_LLM_API_KEY),
                )?;
            }
        }
        Ok(self)
    }

    fn apply(&self, config: &mut WorkbeeConfig) {
        if let Some(url) = &self.base_url {
            config.llm.base_url = Some(url.trim().to_string());
        }
        if let Some(model) = &self.model {
            config.llm.model = model.trim().to_string();
        }
        if let Some(name) = &self.api_key_env {
            config.llm.api_key_env = Some(name.trim().to_string());
        }
    }
}

/// Whether `workbee init` may (and must) ask for the LLM endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptGate {
    /// Ask for the missing values on the terminal.
    Prompt,
    /// Write the configuration from the flags/defaults without asking.
    Proceed,
    /// Refuse: the endpoint is missing, prompting was requested, but no terminal is attached.
    RefuseNonTerminal,
}

/// Decides the prompting gate for [`run`].
///
/// Prompting is only needed while no base URL was supplied; `-y` (`interactive = false`)
/// never prompts and writes the configuration as given. When prompting is expected but stdin
/// or stderr is not a terminal (the ACP terminal-auth flow aside, scripts and CI), init fails
/// with a named remedy instead of silently writing a config no bee can use.
fn prompt_gate(base_url_missing: bool, interactive: bool, can_prompt: bool) -> PromptGate {
    if !base_url_missing || !interactive {
        PromptGate::Proceed
    } else if can_prompt {
        PromptGate::Prompt
    } else {
        PromptGate::RefuseNonTerminal
    }
}

/// Runs `workbee init` against the process environment.
///
/// `interactive` allows prompting for the LLM endpoint when stdin and stderr are terminals.
pub fn run(data_dir: Option<PathBuf>, force: bool, llm: LlmSetup, interactive: bool) -> ExitCode {
    let env = EnvOverrides::from_process_env();
    let can_prompt = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let llm = match prompt_gate(llm.base_url.is_none(), interactive, can_prompt) {
        PromptGate::Prompt => match llm.prompt_missing(&env) {
            Ok(llm) => llm,
            Err(err) => {
                eprintln!("workbee: {err}");
                return ExitCode::FAILURE;
            }
        },
        PromptGate::Proceed => llm,
        PromptGate::RefuseNonTerminal => {
            eprintln!(
                "workbee: no LLM endpoint configured and stdin is not a terminal, so \
                 `workbee init` cannot ask for one; pass --llm-base-url (optionally \
                 --llm-model and --llm-api-key-env), run `workbee init` in a terminal, or \
                 pass -y to write a configuration without an endpoint"
            );
            return ExitCode::FAILURE;
        }
    };
    let has_llm = llm.base_url.is_some();
    match initialise_with_llm(&env, data_dir, force, &llm) {
        Ok(outcome) => {
            if outcome.replaced_existing {
                println!(
                    "workbee: replaced the existing configuration at {}",
                    outcome.config_path.display()
                );
            } else {
                println!(
                    "workbee: wrote configuration to {}",
                    outcome.config_path.display()
                );
            }
            if outcome.ephemeral_fallback {
                println!(
                    "workbee: data_dir fell back to {} because the configured volume is not mounted",
                    outcome.data_dir.display()
                );
            } else {
                println!("workbee: data_dir is {}", outcome.data_dir.display());
            }
            if !has_llm {
                println!(
                    "workbee: no LLM endpoint configured yet; set [llm] base_url in {} \
                     (or re-run with --llm-base-url) before spawning bees",
                    outcome.config_path.display()
                );
            }
            println!("workbee: run `workbee doctor` to verify the host");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("workbee: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Writes the configuration and prepares the data directory.
///
/// `env` is injected so tests can point the command at a throwaway home directory without touching
/// the real one.
#[cfg(test)]
pub fn initialise(
    env: &EnvOverrides,
    data_dir: Option<PathBuf>,
    force: bool,
) -> Result<InitOutcome, InitError> {
    initialise_with_llm(env, data_dir, force, &LlmSetup::default())
}

/// [`initialise`] that also writes `[llm]` values.
pub fn initialise_with_llm(
    env: &EnvOverrides,
    data_dir: Option<PathBuf>,
    force: bool,
    llm: &LlmSetup,
) -> Result<InitOutcome, InitError> {
    initialise_with_checker(env, data_dir, force, llm, &SystemMountChecker)
}

/// Same as [`initialise`], with an injected mount checker.
///
/// The `/Volumes` guard is macOS-specific: on other platforms there is no external-volume concept
/// to verify, so `SystemMountChecker` reports every path as mounted. Tests therefore inject a
/// checker instead of depending on the host platform's behaviour.
fn initialise_with_checker(
    env: &EnvOverrides,
    data_dir: Option<PathBuf>,
    force: bool,
    llm: &LlmSetup,
    checker: &dyn MountChecker,
) -> Result<InitOutcome, InitError> {
    let home = env.home_dir.as_deref().ok_or(InitError::MissingHomeDir)?;
    let config_path = resolve_config_path(env, home)?;

    let mut config = WorkbeeConfig::default();
    llm.apply(&mut config);
    config.validate().map_err(InitError::Core)?;
    let requested = data_dir.unwrap_or_else(|| default_data_dir(env, home));
    // Validate before writing: an unmounted `/Volumes/...` path must fail without creating the
    // config file or any directory.
    let layout = StorageLayout::resolve_with_checker(
        requested,
        config.storage.on_missing_data_dir,
        config.storage.retention.clone(),
        checker,
        Path::new(workbee_core::EPHEMERAL_FALLBACK_DIR),
    )
    .map_err(InitError::Core)?;

    let existing = config_path.exists();
    if existing && !force {
        return Err(InitError::ConfigExists(config_path));
    }

    config.storage.data_dir = Some(layout.data_dir().to_path_buf());
    write_config(&config_path, &config)?;
    layout.ensure_dirs().map_err(InitError::Core)?;

    Ok(InitOutcome {
        replaced_existing: existing,
        config_path,
        data_dir: layout.data_dir().to_path_buf(),
        ephemeral_fallback: layout.is_ephemeral_fallback(),
    })
}

fn resolve_config_path(env: &EnvOverrides, home: &Path) -> Result<PathBuf, InitError> {
    if let Some(explicit) = &env.workbee_config {
        let expanded = expand_tilde(explicit, Some(home));
        if expanded.as_os_str().is_empty() {
            return Err(InitError::MissingHomeDir);
        }
        return Ok(expanded);
    }
    Ok(home.join(".config").join("workbee").join("config.toml"))
}

fn default_data_dir(env: &EnvOverrides, home: &Path) -> PathBuf {
    env.workbee_data_dir
        .as_ref()
        .map(|dir| expand_tilde(dir, Some(home)))
        .unwrap_or_else(|| home.join(".workbee"))
}

fn write_config(path: &Path, config: &WorkbeeConfig) -> Result<(), InitError> {
    let parent = path
        .parent()
        .ok_or_else(|| InitError::InvalidConfigPath(path.to_path_buf()))?;
    std::fs::create_dir_all(parent).map_err(|source| InitError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let rendered = render_config(config)?;
    std::fs::write(path, rendered).map_err(|source| InitError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Renders a commented configuration file from `config`.
pub fn render_config(config: &WorkbeeConfig) -> Result<String, InitError> {
    let body =
        toml::to_string_pretty(config).map_err(|err| InitError::Serialization(err.to_string()))?;
    Ok(format!(
        "# WorkBee configuration. Every safety and resource ceiling lives here and is only ever\n\
         # edited by a human: `workbee mcp` deliberately offers no tool that can change it.\n\
         #\n\
         # data_dir is the single root for worktrees, spills, transcripts, and telemetry. Point it\n\
         # at an external volume to keep the system disk clean; an unmounted /Volumes/... path\n\
         # fails closed instead of creating directories on the system disk.\n\
         #\n\
         # [acp] sets what an ACP client that sends no `_meta.workbee` starts with (defaults to\n\
         # editor, scope_to_cwd = true, keep_worktree = true, reuse_linked_worktree = true).\n\
         # Launch flags (--default-profile, --max-profile, --scope-to-cwd, --keep-worktree,\n\
         # --reuse-linked-worktree) override it per registration.\n\
         # carry_turns replays that many earlier turns into a follow-up prompt (0 disables).\n\
         #\n\
         # [permissions], [presets], [code_mode], and [guardrails] configure every policy boundary:\n\
         # in-place editing (including non-git directories), protected-branch isolation, sandbox\n\
         # network/shell/env_passthrough, Code Mode memory/host-call/spill ceilings, and loop/noop\n\
         # thresholds. Add any number of [mcp.servers.<name>] entries; Code Mode `search_tools`\n\
         # keeps MCP context usage bounded.\n\
         #\n\
         # [llm] is the endpoint bees talk to. Without base_url no session can\n\
         # run. The key is never stored here: name an environment variable (api_key_env), a 0600\n\
         # file (api_key_file) or a command (api_key_command = [\"security\", ...]). protocol picks\n\
         # the wire format: openai_chat (default), openai_responses, anthropic_messages, or\n\
         # google_gemini; add [llm.profiles.editor] (or scout/verifier) to route a profile to\n\
         # another model, protocol, or endpoint. reasoning_effort, thinking_budget_tokens,\n\
         # anthropic_version/anthropic_beta, prompt_cache_key and prompt_cache_retention tune the\n\
         # protocol-specific caching and reasoning fields. Add [llm.pricing] for cost estimates in\n\
         # `workbee usage`. WORKBEE_LLM_BASE_URL and WORKBEE_LLM_MODEL still override the file.\n\
         # After editing, run `workbee broker restart` so the shared daemon picks the change up.\n\
         {body}"
    ))
}

/// Failure modes of `workbee init`.
#[derive(Debug)]
pub enum InitError {
    /// No home directory could be resolved.
    MissingHomeDir,
    /// A configuration file already exists and `--force` was not given.
    ConfigExists(PathBuf),
    /// The resolved configuration path has no parent directory.
    InvalidConfigPath(PathBuf),
    /// The `data_dir` failed validation (for example an unmounted external volume).
    Core(CoreError),
    /// Filesystem I/O failed.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The configuration could not be serialised.
    Serialization(String),
}

impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingHomeDir => write!(f, "no home directory could be resolved"),
            Self::ConfigExists(path) => write!(
                f,
                "{} already exists; re-run with --force to replace it",
                path.display()
            ),
            Self::InvalidConfigPath(path) => {
                write!(f, "{} has no parent directory", path.display())
            }
            Self::Core(err) => write!(f, "{err}"),
            Self::Io { path, source } => write!(f, "I/O error at {}: {source}", path.display()),
            Self::Serialization(err) => write!(f, "could not serialise the configuration: {err}"),
        }
    }
}

impl std::error::Error for InitError {}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use workbee_core::{MissingDataDirPolicy, RetentionConfig};

    fn env_for(home: &Path) -> EnvOverrides {
        EnvOverrides {
            workbee_data_dir: None,
            workbee_config: None,
            home_dir: Some(home.to_path_buf()),
            ..EnvOverrides::default()
        }
    }

    #[test]
    fn prompt_gate_refuses_only_a_missing_endpoint_without_a_terminal() {
        // Terminal-auth / interactive use: ask from the first missing value.
        assert_eq!(prompt_gate(true, true, true), PromptGate::Prompt);
        // Scripts and CI: no terminal to ask on, so fail loudly instead of writing a
        // configuration without an endpoint.
        assert_eq!(
            prompt_gate(true, true, false),
            PromptGate::RefuseNonTerminal
        );
        // `-y` never prompts and keeps the old write-as-given behaviour.
        assert_eq!(prompt_gate(true, false, false), PromptGate::Proceed);
        assert_eq!(prompt_gate(true, false, true), PromptGate::Proceed);
        // A supplied base URL never needs a terminal.
        assert_eq!(prompt_gate(false, true, false), PromptGate::Proceed);
        assert_eq!(prompt_gate(false, true, true), PromptGate::Proceed);
    }

    #[test]
    fn prompt_missing_asks_base_url_model_and_key_variable_in_order() {
        let mut input = std::io::Cursor::new(b"http://127.0.0.1:4000/v1\n\n\n".to_vec());
        let mut output = Vec::new();
        let llm = LlmSetup::default()
            .prompt_missing_from(&mut input, &mut output, &EnvOverrides::default())
            .expect("prompt from a scripted terminal");
        assert_eq!(llm.base_url.as_deref(), Some("http://127.0.0.1:4000/v1"));
        assert_eq!(llm.model.as_deref(), Some(workbee_core::DEFAULT_LLM_MODEL));
        assert_eq!(
            llm.api_key_env.as_deref(),
            Some(workbee_core::ENV_WORKBEE_LLM_API_KEY)
        );
        let questions = String::from_utf8(output).expect("questions are utf-8");
        for expected in [
            "base URL",
            "model",
            "environment variable holding the API key",
        ] {
            assert!(questions.contains(expected), "{expected}: {questions}");
        }

        // An empty base URL answer means "set it later": nothing else is asked.
        let mut input = std::io::Cursor::new(b"\n".to_vec());
        let mut output = Vec::new();
        let llm = LlmSetup::default()
            .prompt_missing_from(&mut input, &mut output, &EnvOverrides::default())
            .expect("empty answer");
        assert_eq!(llm.base_url, None);
        assert_eq!(llm.model, None);
        assert_eq!(llm.api_key_env, None);
    }

    #[test]
    fn render_config_round_trips_through_the_loader() {
        let mut config = WorkbeeConfig::default();
        config.storage.data_dir = Some(PathBuf::from("/tmp/workbee-test-data"));
        let rendered = render_config(&config).expect("render");
        // `toml` parses `#` comments natively, so the rendered file must load unchanged.
        let parsed: WorkbeeConfig = toml::from_str(&rendered).expect("parse");
        assert_eq!(parsed, config);
    }

    #[test]
    fn existing_config_is_preserved_without_force() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        let config_path = home.join(".config/workbee/config.toml");
        std::fs::create_dir_all(config_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&config_path, "# hand written\n").expect("write");

        let err = initialise(&env_for(&home), None, false).expect_err("must not overwrite");
        assert!(matches!(err, InitError::ConfigExists(path) if path == config_path));
        assert_eq!(
            std::fs::read_to_string(&config_path).expect("read"),
            "# hand written\n"
        );
        assert!(
            !home.join(".workbee").exists(),
            "a refused init must not create the data dir"
        );
    }

    /// Reports every volume as *not* mounted, so the `/Volumes` guard is reachable on any host.
    #[derive(Debug)]
    struct NeverMounted;

    impl MountChecker for NeverMounted {
        fn is_separate_mount(&self, _volume_mount_point: &Path) -> Result<bool, CoreError> {
            Ok(false)
        }
    }

    #[test]
    fn unmounted_volume_fails_before_writing_anything() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        let unmounted = tmp.path().join("WorkBeeData");
        // `/Volumes/<Vol>/...` is what the guard inspects, so the injected path only needs that
        // *shape*: the checker decides whether it is mounted.
        let requested = PathBuf::from("/Volumes/WorkBeeInitMissing-0123456789/WorkBeeData");
        let err = initialise_with_checker(
            &env_for(&home),
            Some(requested.clone()),
            false,
            &LlmSetup::default(),
            &NeverMounted,
        )
        .expect_err("an unmounted volume must fail");
        assert!(
            matches!(err, InitError::Core(CoreError::UnmountedVolume { .. })),
            "expected UnmountedVolume, got {err:?}"
        );
        assert!(
            !home.join(".config/workbee/config.toml").exists(),
            "a failed init must not write a config"
        );
        assert!(!unmounted.exists());
    }

    #[test]
    fn a_mounted_volume_is_not_rejected_by_the_guard() {
        // The mirror case, so the failure test above cannot be passing merely because every
        // `/Volumes` path is refused. This asserts the guard's *decision* instead of running init:
        // actually creating directories under `/Volumes` is writable as root on a Linux runner but
        // not on macOS, so doing so would make the test platform-dependent — the very defect being
        // fixed here.
        #[derive(Debug)]
        struct AlwaysMounted;

        impl MountChecker for AlwaysMounted {
            fn is_separate_mount(&self, _volume_mount_point: &Path) -> Result<bool, CoreError> {
                Ok(true)
            }
        }

        let tmp = tempdir().expect("tmp");
        let requested = PathBuf::from("/Volumes/WorkBeeInitPresent/WorkBeeData");
        let layout = StorageLayout::resolve_with_checker(
            requested.clone(),
            MissingDataDirPolicy::Fail,
            RetentionConfig::default(),
            &AlwaysMounted,
            &tmp.path().join("ephemeral"),
        )
        .expect("a mounted volume must pass the guard");
        assert_eq!(layout.data_dir(), requested);
        assert!(!layout.is_ephemeral_fallback());
    }

    #[test]
    fn force_replaces_an_existing_configuration() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        let data = home.join("data");
        let config_path = home.join(".config/workbee/config.toml");
        std::fs::create_dir_all(config_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&config_path, "# hand written\n").expect("write");

        let outcome =
            initialise(&env_for(&home), Some(data.clone()), true).expect("force must replace");
        assert!(outcome.replaced_existing);
        assert_eq!(outcome.config_path, config_path);
        assert_eq!(outcome.data_dir, data);
        let rendered = std::fs::read_to_string(&config_path).expect("read");
        assert!(rendered.contains("data_dir"));
        assert!(data.join("transcripts").is_dir());
    }

    #[test]
    fn explicit_config_path_and_data_dir_env_are_honoured() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        let custom_config = tmp.path().join("custom/config.toml");
        let env = EnvOverrides {
            workbee_data_dir: Some(tmp.path().join("env-data")),
            workbee_config: Some(custom_config.clone()),
            home_dir: Some(home.clone()),
            ..EnvOverrides::default()
        };
        let outcome = initialise(&env, None, false).expect("init");
        assert_eq!(outcome.config_path, custom_config);
        assert_eq!(outcome.data_dir, tmp.path().join("env-data"));
    }

    #[test]
    fn a_fresh_init_writes_a_loadable_config() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        let data = home.join("data");
        let outcome = initialise(&env_for(&home), Some(data.clone()), false).expect("init");
        assert!(!outcome.replaced_existing);

        let raw = std::fs::read_to_string(&outcome.config_path).expect("read");
        let parsed: WorkbeeConfig = toml::from_str(&raw).expect("parse");
        assert_eq!(parsed.storage.data_dir.as_deref(), Some(data.as_path()));
        for dir in [
            data.join("worktrees"),
            data.join("spills"),
            data.join("transcripts"),
        ] {
            assert!(dir.is_dir(), "{} must exist", dir.display());
        }
    }

    #[test]
    fn llm_settings_are_written_and_load_back_as_the_runner_endpoint() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        let env = env_for(&home);
        let llm = LlmSetup {
            base_url: Some("http://127.0.0.1:4000/v1".to_string()),
            model: Some("fast-coder".to_string()),
            api_key_env: Some("MY_GATEWAY_KEY".to_string()),
        };
        let outcome =
            initialise_with_llm(&env, Some(tmp.path().join("data")), false, &llm).expect("init");
        let raw = std::fs::read_to_string(&outcome.config_path).expect("config");
        assert!(raw.contains("[llm]"), "{raw}");
        assert!(
            raw.contains("base_url = \"http://127.0.0.1:4000/v1\""),
            "{raw}"
        );

        let loaded = WorkbeeConfig::load_with_env(&env).expect("reload");
        let endpoint = loaded
            .config
            .llm
            .resolve(workbee_core::PolicyProfile::Scout, Some(&home))
            .expect("endpoint");
        assert_eq!(endpoint.model, "fast-coder");
        assert_eq!(
            endpoint.protocol,
            workbee_core::llm_config::LlmProtocol::OpenAiChat
        );
        assert_eq!(
            endpoint.api_key,
            workbee_core::ApiKeySource::Env {
                name: "MY_GATEWAY_KEY".to_string()
            }
        );

        // The rendered template names every protocol it can select.
        for protocol in workbee_core::llm_config::LlmProtocol::ALL {
            assert!(
                raw.contains(protocol.as_str()),
                "the template must document {protocol}: {raw}"
            );
        }

        let bad = LlmSetup {
            base_url: Some("localhost:4000".to_string()),
            ..LlmSetup::default()
        };
        let err = initialise_with_llm(&env, Some(tmp.path().join("data")), true, &bad)
            .expect_err("a malformed URL is rejected before writing");
        assert!(err.to_string().contains("base_url"), "{err}");
    }

    #[test]
    fn a_profile_protocol_written_by_hand_survives_a_reload() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        let env = env_for(&home);
        let llm = LlmSetup {
            base_url: Some("https://api.anthropic.com".to_string()),
            model: Some("claude-sonnet-4".to_string()),
            api_key_env: Some("ANTHROPIC_KEY".to_string()),
        };
        let outcome =
            initialise_with_llm(&env, Some(tmp.path().join("data")), false, &llm).expect("init");
        let raw = std::fs::read_to_string(&outcome.config_path).expect("config");
        let raw = raw.replace(
            "protocol = \"openai_chat\"",
            "protocol = \"openai_responses\"",
        );
        let raw = format!(
            "{raw}\n[llm.profiles.editor]\nprotocol = \"anthropic_messages\"\nmodel = \"claude-sonnet-4\"\n"
        );
        std::fs::write(&outcome.config_path, raw).expect("rewrite");

        let loaded = WorkbeeConfig::load_with_env(&env).expect("reload");
        assert_eq!(
            loaded
                .config
                .llm
                .protocol_for(workbee_core::PolicyProfile::Scout),
            workbee_core::llm_config::LlmProtocol::OpenAiResponses
        );
        assert_eq!(
            loaded
                .config
                .llm
                .protocol_for(workbee_core::PolicyProfile::Editor),
            workbee_core::llm_config::LlmProtocol::AnthropicMessages
        );
    }
}
