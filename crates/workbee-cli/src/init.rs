//! `workbee init`: write `config.toml` and prepare the selected `data_dir`.
//!
//! The command never silently replaces an existing configuration: an existing file is reported and
//! preserved unless `--force` is given, because the file also carries this host's safety ceilings.
//! The `data_dir` is validated through [`StorageLayout::resolve`] *before* anything is created, so
//! an unmounted external volume cannot produce directories on the system disk.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use workbee_broker::{ChatMessage, LlmClient, LlmClientConfig, LlmError};
use workbee_codemode::{
    ApplyPatchRequest, CodeModeEngine, CodeModeError, EditFileRequest, ExecuteCodeRequest,
    GitShowRequest, HostFuture, HostTools, ListFilesRequest, McpBridge, PublishPrRequest,
    ReadFileRequest, ReadSkillRequest, ReadSpillRequest, RunPresetRequest, SearchTextRequest,
};
use workbee_core::{
    CoreError, EnvOverrides, LlmConfig, LlmEndpointOverride, MountChecker, PolicyConfig,
    PolicyEngine, PolicyProfile, StorageLayout, SystemMountChecker, WorkbeeConfig, expand_tilde,
    fixed_tool_schemas_json,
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

/// Preset families `workbee init --preset` can select.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitPreset {
    /// A locally detected free endpoint (Ollama by default, LM Studio second).
    Local,
    /// One cloud endpoint named by `--llm-base-url` / `--llm-model`.
    Cloud,
    /// A different model per profile (`[llm.profiles.scout|editor|verifier]`).
    PerRole,
    /// Hand-specified endpoint via the `--llm-*` flags (the pre-preset behaviour).
    Custom,
}

impl InitPreset {
    /// Stable CLI spelling (`local`, `cloud`, `per-role`, `custom`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Cloud => "cloud",
            Self::PerRole => "per-role",
            Self::Custom => "custom",
        }
    }
}

/// Per-profile model choices (`--llm-scout-model` and friends).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProfileModels {
    /// `[llm.profiles.scout] model` (the cheap, read-only explorer).
    pub scout: Option<String>,
    /// `[llm.profiles.editor] model` (the mid-tier writer).
    pub editor: Option<String>,
    /// `[llm.profiles.verifier] model` (the strict reviewer).
    pub verifier: Option<String>,
}

impl ProfileModels {
    fn apply(&self, config: &mut WorkbeeConfig) {
        let over = |model: &Option<String>| {
            model.as_ref().map(|model| LlmEndpointOverride {
                model: Some(model.trim().to_string()),
                ..LlmEndpointOverride::default()
            })
        };
        if let Some(scout) = over(&self.scout) {
            config.llm.profiles.scout = Some(scout);
        }
        if let Some(editor) = over(&self.editor) {
            config.llm.profiles.editor = Some(editor);
        }
        if let Some(verifier) = over(&self.verifier) {
            config.llm.profiles.verifier = Some(verifier);
        }
    }

    fn is_empty(&self) -> bool {
        self.scout.is_none() && self.editor.is_none() && self.verifier.is_none()
    }
}

/// `[llm]` values given to `workbee init`.
#[derive(Debug, Default, Clone)]
pub struct LlmSetup {
    /// `[llm] base_url`.
    pub base_url: Option<String>,
    /// `[llm] model`.
    pub model: Option<String>,
    /// `[llm] api_key_env`.
    pub api_key_env: Option<String>,
    /// `[llm] api_key_file` (a path only; the file is never read by init).
    pub api_key_file: Option<PathBuf>,
    /// `[llm] protocol`.
    pub protocol: Option<workbee_core::llm_config::LlmProtocol>,
    /// Print a structured JSON result instead of the human summary (`--json`).
    pub json: bool,
    /// Preset family selected with `--preset` (`None` keeps the flag-driven behaviour).
    pub preset: Option<InitPreset>,
    /// Per-profile models (`[llm.profiles.*]`).
    pub profiles: ProfileModels,
    /// Skip the pre-write smoke test (`--skip-smoke-test`).
    pub skip_smoke_test: bool,
}

impl LlmSetup {
    /// Asks for missing values on the process terminals.
    fn prompt_missing(
        self,
        env: &EnvOverrides,
        detected: &[DetectedEndpoint],
    ) -> std::io::Result<Self> {
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        let mut output = std::io::stderr().lock();
        self.prompt_missing_from(&mut input, &mut output, env, detected)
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
        detected: &[DetectedEndpoint],
    ) -> std::io::Result<Self> {
        let magpie = detected
            .iter()
            .find(|endpoint| endpoint.name == "Magpie" && endpoint.error.is_none());
        writeln!(
            output,
            "workbee init: the LLM endpoint bees talk to (OpenAI-compatible /v1 API)."
        )?;
        if let Some(magpie) = magpie {
            writeln!(
                output,
                "workbee init: detected Magpie gateway at {}.",
                magpie.base_url
            )?;
            writeln!(
                output,
                "  1) recommended: run `magpie plugin add npm:magpie-agent-workbee`, \
                 then let the plugin register this gateway with WorkBee"
            )?;
            writeln!(
                output,
                "  2) direct: point [llm] base_url at {}, then choose a model or \
                 route group below",
                magpie.base_url
            )?;
            if !magpie.route_groups.is_empty() {
                writeln!(
                    output,
                    "     route groups: {}",
                    magpie.route_groups.join(", ")
                )?;
            }
            if !magpie.models.is_empty() {
                writeln!(output, "     models: {}", magpie.models.join(", "))?;
            }
        }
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
        if let Some(magpie) = magpie {
            let choice = ask(
                "  Magpie path (1 = recommended plugin, 2 = direct gateway)",
                Some(if self.base_url.is_none() { "1" } else { "2" }),
            )?;
            if choice.as_deref() == Some("1") {
                return Ok(self);
            }
            if self.base_url.is_none() {
                self.base_url = Some(magpie.base_url.clone());
            }
            if self.model.is_none() {
                let default_model = magpie
                    .models
                    .first()
                    .map(String::as_str)
                    .or(env.llm_model.as_deref());
                self.model = ask("  model or route group (e.g. group/...)", default_model)?;
            }
            if self.api_key_env.is_none() && self.api_key_file.is_none() {
                let source = ask("  API key source (env/file/none)", Some("env"))?;
                let source_kind = source
                    .as_deref()
                    .unwrap_or("env")
                    .trim()
                    .to_ascii_lowercase();
                match source_kind.as_str() {
                    "file" | "f" => {
                        self.api_key_file = ask("  API key file path", None)?.map(PathBuf::from);
                    }
                    "none" | "n" => {}
                    _ => {
                        self.api_key_env = ask(
                            "  environment variable holding the API key",
                            Some(workbee_core::ENV_WORKBEE_LLM_API_KEY),
                        )?;
                    }
                }
            }
            return Ok(self);
        }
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
        if let Some(path) = &self.api_key_file {
            config.llm.api_key_file = Some(path.clone());
        }
        if let Some(protocol) = self.protocol {
            config.llm.protocol = protocol;
        }
        self.profiles.apply(config);
    }

    /// Fills still-missing values from the selected preset, the process environment and the
    /// detected local endpoints. Explicit flags always win; the API key *value* is never
    /// read here, only the presence of variable names.
    fn resolve_preset(&mut self, env: &EnvOverrides, detected: &[DetectedEndpoint]) {
        let detected_base = detected
            .iter()
            .find(|endpoint| endpoint.error.is_none())
            .map(|endpoint| endpoint.base_url.clone());
        let detected_model = detected
            .iter()
            .find_map(|endpoint| endpoint.models.first().cloned());
        match self.preset {
            Some(InitPreset::Local) | Some(InitPreset::PerRole) => {
                if self.base_url.is_none() {
                    self.base_url = env.llm_base_url.clone().or(detected_base);
                }
                if self.base_url.is_none() {
                    self.base_url = Some(OLLAMA_BASE_URL.to_string());
                }
            }
            Some(InitPreset::Cloud) => {
                if self.base_url.is_none() {
                    self.base_url = env.llm_base_url.clone();
                }
            }
            Some(InitPreset::Custom) | None => {}
        }
        if self.model.is_none() {
            self.model = env.llm_model.clone().or_else(|| match self.preset {
                Some(InitPreset::Local) | Some(InitPreset::PerRole) => detected_model.clone(),
                _ => None,
            });
        }
        // A cloud-facing preset names the first common key variable that is set (name only);
        // a local preset needs no key at all.
        if self.api_key_env.is_none()
            && self.api_key_file.is_none()
            && matches!(self.preset, Some(InitPreset::Cloud))
        {
            self.api_key_env = Some(
                first_present_api_key_env_var()
                    .unwrap_or(workbee_core::ENV_WORKBEE_LLM_API_KEY)
                    .to_string(),
            );
        }
        if matches!(self.preset, Some(InitPreset::PerRole)) || !self.profiles.is_empty() {
            let fallback = self
                .model
                .clone()
                .or_else(|| detected_model.clone())
                .unwrap_or_else(|| workbee_core::DEFAULT_LLM_MODEL.to_string());
            if self.profiles.scout.is_none() {
                self.profiles.scout = Some(fallback.clone());
            }
            if self.profiles.editor.is_none() {
                self.profiles.editor = Some(self.model.clone().unwrap_or_else(|| fallback.clone()));
            }
            if self.profiles.verifier.is_none() {
                self.profiles.verifier = Some(fallback);
            }
            // `[llm].model` stays the editor default so profile-less sessions use it.
            if let Some(editor) = &self.profiles.editor {
                self.model = Some(editor.clone());
            }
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

/// Reports a failed `workbee init` without ever mixing formats on stdout.
///
/// With `--json`, stdout carries one `{"ok":false,"error":...}` object so a
/// script (or an AI agent) can parse every failure path the same way; otherwise
/// the message goes to stderr exactly as before.
fn print_init_error(json: bool, message: &str) {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "ok": false,
                "error": message,
            })
        );
    } else {
        eprintln!("workbee: {message}");
    }
}

/// Runs `workbee init` against the process environment.
///
/// `interactive` allows prompting for the LLM endpoint when stdin and stderr are terminals.
pub fn run(
    data_dir: Option<PathBuf>,
    force: bool,
    mut llm: LlmSetup,
    interactive: bool,
) -> ExitCode {
    let env = EnvOverrides::from_process_env();
    let can_prompt = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let gate = prompt_gate(llm.base_url.is_none(), interactive, can_prompt);
    let prompted = gate == PromptGate::Prompt;
    // Detection runs for the terminal-auth prompt flow and whenever a preset was selected;
    // plain flag-driven runs keep their historic, probe-free behaviour.
    let json_requested = llm.json;
    let detected = if prompted || llm.preset.is_some() || json_requested {
        let found =
            detect_local_endpoints_sync(&magpie_base_url(), OLLAMA_BASE_URL, LM_STUDIO_BASE_URL);
        if !json_requested {
            print_detection(&found);
        }
        found
    } else {
        Vec::new()
    };
    llm = match gate {
        PromptGate::Prompt => {
            llm.resolve_preset(&env, &detected);
            if llm.preset.is_some() && llm.base_url.is_some() {
                llm
            } else {
                match llm.prompt_missing(&env, &detected) {
                    Ok(llm) => llm,
                    Err(err) => {
                        print_init_error(json_requested, &err.to_string());
                        return ExitCode::FAILURE;
                    }
                }
            }
        }
        PromptGate::Proceed => {
            llm.resolve_preset(&env, &detected);
            llm
        }
        PromptGate::RefuseNonTerminal => {
            print_init_error(
                llm.json,
                "no LLM endpoint configured and stdin is not a terminal, so \
                 `workbee init` cannot ask for one; pass --llm-base-url (optionally \
                 --llm-model and --llm-api-key-env), run `workbee init` in a terminal, or \
                 pass -y to write a configuration without an endpoint",
            );
            return ExitCode::FAILURE;
        }
    };
    let has_llm = llm.base_url.is_some();
    if !llm.json
        && let Some(preset) = llm.preset
    {
        println!("workbee: using the `{}` preset", preset.as_str());
    }
    // The smoke test guards the flows that chose the endpoint for the user (terminal-auth
    // prompting or a preset). A purely flag-driven run keeps writing as given, and
    // `--skip-smoke-test` is the explicit escape hatch in every flow.
    let smoke_required = !llm.skip_smoke_test && has_llm && (prompted || llm.preset.is_some());
    let mut smoke_verdict_value: Option<String> = None;
    if smoke_required {
        match run_smoke_sync(&env, &llm) {
            SmokeVerdict::Passed { host_calls } => {
                smoke_verdict_value = Some(format!("passed ({host_calls} host call(s))"));
                if !llm.json {
                    println!(
                        "workbee: smoke test passed (execute_code completed a tools.* call, \
                         {host_calls} host call(s))"
                    );
                }
            }
            SmokeVerdict::Failed { reason } => {
                eprintln!("workbee: smoke test failed: {reason}");
                let write_anyway = if prompted && can_prompt {
                    prompt_write_anyway()
                } else {
                    eprintln!(
                        "workbee: configuration was not written; choose another model \
                         (--llm-model / --preset) or re-run with --skip-smoke-test to \
                         write it anyway"
                    );
                    false
                };
                if !write_anyway {
                    if prompted && can_prompt {
                        eprintln!(
                            "workbee: configuration was not written; choose another model \
                             or re-run with --skip-smoke-test to write it anyway"
                        );
                    }
                    if llm.json {
                        print_init_error(
                            true,
                            &format!("smoke test failed: {reason}; configuration was not written"),
                        );
                    }
                    return ExitCode::FAILURE;
                }
                if !llm.json {
                    println!("workbee: writing the configuration anyway, as requested");
                }
            }
        }
    }
    let smoke_verdict = if smoke_required {
        smoke_verdict_value.clone()
    } else {
        None
    };
    match initialise_with_llm(&env, data_dir, force, &llm) {
        Ok(outcome) => {
            if llm.json {
                print_init_json(&outcome, &llm, &detected, smoke_verdict.as_deref());
            } else {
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
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            print_init_error(llm.json, &err.to_string());
            ExitCode::FAILURE
        }
    }
}

/// Prints the structured `--json` result for a successful init (never any key value).
fn print_init_json(
    outcome: &InitOutcome,
    llm: &LlmSetup,
    detected: &[DetectedEndpoint],
    smoke_verdict: Option<&str>,
) {
    let endpoints: Vec<serde_json::Value> = detected
        .iter()
        .map(|endpoint| {
            serde_json::json!({
                "name": endpoint.name,
                "base_url": endpoint.base_url,
                "models": endpoint.models,
                "route_groups": endpoint.route_groups,
                "reachable": endpoint.error.is_none(),
                "error": endpoint.error,
            })
        })
        .collect();
    let mut config = WorkbeeConfig::default();
    llm.apply(&mut config);
    // `init` never writes a key into the file, so a stored key can only have been there already;
    // it is reported by kind and never by value.
    let key_source = if config.llm.api_key_file.is_some() {
        serde_json::json!({ "kind": "file", "path": config.llm.api_key_file })
    } else if let Some(name) = &config.llm.api_key_env {
        serde_json::json!({ "kind": "env", "env": name })
    } else if config
        .llm
        .api_key
        .as_ref()
        .is_some_and(|key| !key.is_empty())
    {
        serde_json::json!({ "kind": "config" })
    } else {
        serde_json::json!({ "kind": "none" })
    };
    let body = serde_json::json!({
        "ok": true,
        "config_path": outcome.config_path,
        "data_dir": outcome.data_dir,
        "replaced_existing": outcome.replaced_existing,
        "ephemeral_fallback": outcome.ephemeral_fallback,
        "preset": llm.preset.map(|preset| preset.as_str()),
        "llm": {
            "base_url": config.llm.base_url,
            "model": config.llm.model,
            "protocol": config.llm.protocol.as_str(),
            "key_source": key_source,
            "profiles": {
                "scout": config.llm.profiles.scout.as_ref().and_then(|over| over.model.clone()),
                "editor": config.llm.profiles.editor.as_ref().and_then(|over| over.model.clone()),
                "verifier": config.llm.profiles.verifier.as_ref().and_then(|over| over.model.clone()),
            },
        },
        "smoke_test": smoke_verdict,
        "detected_endpoints": endpoints,
    });
    println!("{body}");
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

// ---------------------------------------------------------------------------------------------
// Local endpoint detection (names and model ids only; key values are never read or printed)
// ---------------------------------------------------------------------------------------------

/// Default Magpie gateway base URL probed first by `workbee init`.
pub const MAGPIE_BASE_URL: &str = "http://127.0.0.1:3425/v1";
/// Short timeout for the Magpie gateway probe so a missing gateway never slows init.
pub const MAGPIE_PROBE_TIMEOUT: Duration = Duration::from_millis(800);
/// Overall deadline for the concurrent loopback detection in `workbee init`.
///
/// Every probe leg is individually capped as well; this bounds the parallel join
/// so a gateway that answers headers and then stalls the body cannot hang init.
pub const DETECT_OVERALL_TIMEOUT: Duration = Duration::from_millis(1500);
/// Environment variable overriding the Magpie gateway base URL (used by tests).
pub const ENV_WORKBEE_MAGPIE_URL: &str = "WORKBEE_MAGPIE_URL";
/// Recommended Magpie plugin command shown when a gateway is detected.
pub const MAGPIE_PLUGIN_COMMAND: &str = "magpie plugin add npm:magpie-agent-workbee";

/// Default Ollama OpenAI-compatible base URL probed by `workbee init`.
pub const OLLAMA_BASE_URL: &str = "http://127.0.0.1:11434/v1";
/// Default LM Studio OpenAI-compatible base URL probed by `workbee init`.
pub const LM_STUDIO_BASE_URL: &str = "http://127.0.0.1:1234/v1";

/// Common environment variables that may hold an LLM API key.
///
/// `workbee init` only ever reports whether one of these names is *set*; the value behind the
/// name is never read, printed, logged, or written to the configuration.
pub const COMMON_API_KEY_ENV_VARS: &[&str] = &[
    "WORKBEE_LLM_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
    "MOONSHOT_API_KEY",
    "KIMI_API_KEY",
    "MINIMAX_API_KEY",
    "ZHIPU_API_KEY",
    "GLM_API_KEY",
    "DASHSCOPE_API_KEY",
    "QWEN_API_KEY",
    "XAI_API_KEY",
    "GROQ_API_KEY",
    "MISTRAL_API_KEY",
    "COHERE_API_KEY",
];

/// One local endpoint found (or missed) by detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedEndpoint {
    /// Human-readable endpoint name (`Magpie`, `Ollama`, `LM Studio`).
    pub name: &'static str,
    /// OpenAI-compatible base URL that was probed.
    pub base_url: String,
    /// Model ids the endpoint listed (empty when unreachable or unlisted).
    pub models: Vec<String>,
    /// Route-group ids (`group/*`) the endpoint listed; only Magpie populates this.
    pub route_groups: Vec<String>,
    /// Secret-free reason the probe failed, when it did.
    pub error: Option<String>,
}

/// `true` when the environment variable `name` is set. The value is never inspected.
pub fn env_var_is_set(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

/// Names of common API-key variables that are currently set (names only, never values).
pub fn present_api_key_env_vars() -> Vec<&'static str> {
    present_api_key_env_vars_matching(env_var_is_set)
}

fn present_api_key_env_vars_matching(is_set: impl Fn(&str) -> bool) -> Vec<&'static str> {
    COMMON_API_KEY_ENV_VARS
        .iter()
        .copied()
        .filter(|name| is_set(name))
        .collect()
}

/// The first common API-key variable that is set (name only), when one is.
pub fn first_present_api_key_env_var() -> Option<&'static str> {
    present_api_key_env_vars().into_iter().next()
}

/// Lists the models one OpenAI-compatible endpoint advertises, through the same
/// [`LlmClient::probe`] the doctor uses. Host and port are parameters so tests can point
/// detection at a fake loopback server.
pub async fn probe_endpoint_models(base_url: &str) -> Result<Vec<String>, String> {
    probe_endpoint_models_timeout(base_url, Duration::from_secs(3)).await
}

/// [`probe_endpoint_models`] with an explicit probe timeout (Magpie uses 800ms).
pub async fn probe_endpoint_models_timeout(
    base_url: &str,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    // The broker's probe reads the whole response body (`response.json().await`)
    // with no deadline of its own, so a server that sends headers and then stalls
    // the body would hang past the connect/idle timeouts configured below. Bound
    // the *entire* request — connect, headers and body — here instead.
    let probe = async {
        let llm = LlmConfig {
            base_url: Some(base_url.to_string()),
            model: "workbee-probe".to_string(),
            max_retries: 0,
            ..LlmConfig::default()
        };
        let endpoint = llm
            .resolve(PolicyProfile::Scout, None)
            .ok_or_else(|| format!("no endpoint resolved for {base_url}"))?;
        let mut config = LlmClientConfig::from_resolved(&endpoint);
        config.connect_timeout = timeout.min(Duration::from_secs(2));
        config.stream_idle_timeout = timeout;
        let client = LlmClient::new(config).map_err(|err| err.to_string())?;
        let report = client.probe().await.map_err(|err| err.to_string())?;
        Ok::<Vec<String>, String>(report.models)
    };
    match tokio::time::timeout(timeout, probe).await {
        Ok(result) => result,
        Err(_) => Err(format!("probe of {base_url} timed out after {timeout:?}")),
    }
}

/// Splits listed model ids into plain models and Magpie `group/*` route groups.
pub fn split_route_groups(models: &[String]) -> (Vec<String>, Vec<String>) {
    let (groups, plain): (Vec<_>, Vec<_>) = models.iter().partition(|id| id.starts_with("group/"));
    (
        plain.into_iter().cloned().collect(),
        groups.into_iter().cloned().collect(),
    )
}

/// Validates a candidate Magpie base URL from `WORKBEE_MAGPIE_URL`.
///
/// Only `http`/`https` URLs with a non-empty authority are accepted; anything
/// else (a bare host, another scheme, whitespace) is rejected so the caller can
/// ignore the override and warn instead of probing a URL WorkBee never meant.
pub fn validated_magpie_base_url(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if host.is_empty() || host.starts_with(':') {
        return None;
    }
    Some(trimmed.to_string())
}

/// The validated `WORKBEE_MAGPIE_URL` override, when one is set.
///
/// An invalid value is ignored with a warning on stderr instead of silently
/// changing which gateway gets probed.
pub fn magpie_url_override() -> Option<String> {
    let value = std::env::var(ENV_WORKBEE_MAGPIE_URL).ok()?;
    if value.trim().is_empty() {
        return None;
    }
    match validated_magpie_base_url(&value) {
        Some(url) => Some(url),
        None => {
            eprintln!(
                "workbee: ignoring invalid {ENV_WORKBEE_MAGPIE_URL} value (expected an \
                 http:// or https:// URL); falling back to {MAGPIE_BASE_URL}"
            );
            None
        }
    }
}

/// Detected Magpie base URL: the validated `WORKBEE_MAGPIE_URL` override when
/// set, else the default gateway.
pub fn magpie_base_url() -> String {
    magpie_url_override().unwrap_or_else(|| MAGPIE_BASE_URL.to_string())
}

/// Probes every local endpoint concurrently, Magpie first, and lists their models.
///
/// The Magpie probe uses the short [`MAGPIE_PROBE_TIMEOUT`]; the other endpoints
/// keep their longer per-leg probe timeouts. Every leg is additionally bounded
/// by [`DETECT_OVERALL_TIMEOUT`] on its own: a stalled leg is reported
/// unreachable while legs that already answered keep their results.
pub async fn detect_endpoints(
    magpie_base: &str,
    ollama_base: &str,
    lm_studio_base: &str,
) -> Vec<DetectedEndpoint> {
    // Each leg gets its own deadline so one stalled endpoint cannot discard
    // the results of endpoints that already answered.
    async fn bounded<F>(base_url: &str, probe: F) -> Result<Vec<String>, String>
    where
        F: std::future::Future<Output = Result<Vec<String>, String>>,
    {
        match tokio::time::timeout(DETECT_OVERALL_TIMEOUT, probe).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "probe of {base_url} timed out after {DETECT_OVERALL_TIMEOUT:?}"
            )),
        }
    }
    let (magpie_result, ollama_result, lm_result) = tokio::join!(
        bounded(
            magpie_base,
            probe_endpoint_models_timeout(magpie_base, MAGPIE_PROBE_TIMEOUT)
        ),
        bounded(ollama_base, probe_endpoint_models(ollama_base)),
        bounded(lm_studio_base, probe_endpoint_models(lm_studio_base)),
    );
    let mut found = Vec::with_capacity(3);
    match magpie_result {
        Ok(models) => {
            let (plain, groups) = split_route_groups(&models);
            found.push(DetectedEndpoint {
                name: "Magpie",
                base_url: magpie_base.to_string(),
                models: plain,
                route_groups: groups,
                error: None,
            });
        }
        Err(error) => found.push(DetectedEndpoint {
            name: "Magpie",
            base_url: magpie_base.to_string(),
            models: Vec::new(),
            route_groups: Vec::new(),
            error: Some(format!("{error}; run `magpie status` to check the gateway")),
        }),
    }
    for (name, base_url, result) in [
        ("Ollama", ollama_base, ollama_result),
        ("LM Studio", lm_studio_base, lm_result),
    ] {
        match result {
            Ok(models) => found.push(DetectedEndpoint {
                name,
                base_url: base_url.to_string(),
                models,
                route_groups: Vec::new(),
                error: None,
            }),
            Err(error) => found.push(DetectedEndpoint {
                name,
                base_url: base_url.to_string(),
                models: Vec::new(),
                route_groups: Vec::new(),
                error: Some(error),
            }),
        }
    }
    found
}

/// Synchronous [`detect_endpoints`] for the operator command.
fn detect_local_endpoints_sync(
    magpie_base: &str,
    ollama_base: &str,
    lm_studio_base: &str,
) -> Vec<DetectedEndpoint> {
    match crate::ops::block_on(detect_endpoints(magpie_base, ollama_base, lm_studio_base)) {
        Ok(found) => found,
        Err(err) => vec![DetectedEndpoint {
            name: "local endpoint detection",
            base_url: ollama_base.to_string(),
            models: Vec::new(),
            route_groups: Vec::new(),
            error: Some(err.to_string()),
        }],
    }
}

fn print_detection(detected: &[DetectedEndpoint]) {
    for endpoint in detected {
        match &endpoint.error {
            None if endpoint.name == "Magpie" => {
                println!(
                    "workbee: detected Magpie gateway at {}: models {}; route groups {}; \
                     recommended: `{MAGPIE_PLUGIN_COMMAND}`",
                    endpoint.base_url,
                    if endpoint.models.is_empty() {
                        "(none listed)".to_string()
                    } else {
                        endpoint.models.join(", ")
                    },
                    if endpoint.route_groups.is_empty() {
                        "(none listed)".to_string()
                    } else {
                        endpoint.route_groups.join(", ")
                    }
                );
            }
            None if !endpoint.models.is_empty() => {
                let shown: Vec<&str> = endpoint.models.iter().take(5).map(String::as_str).collect();
                let extra = endpoint.models.len().saturating_sub(shown.len());
                let suffix = if extra > 0 {
                    format!(" (+{extra} more)")
                } else {
                    String::new()
                };
                println!(
                    "workbee: detected {} at {}: models {}{suffix}",
                    endpoint.name,
                    endpoint.base_url,
                    shown.join(", ")
                );
            }
            None => println!(
                "workbee: {} at {} is reachable but lists no models",
                endpoint.name, endpoint.base_url
            ),
            Some(error) => println!(
                "workbee: {} at {} was not reachable ({error})",
                endpoint.name, endpoint.base_url
            ),
        }
    }
    let present = present_api_key_env_vars();
    if !present.is_empty() {
        println!(
            "workbee: API key environment variables set (names only): {}",
            present.join(", ")
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Pre-write smoke test: one minimal bee must complete a real execute_code (tools.*) call
// ---------------------------------------------------------------------------------------------

/// Wall-clock budget for the pre-write smoke test.
pub const SMOKE_TEST_TIMEOUT: Duration = Duration::from_secs(45);

/// Code the smoke prompt asks the model to run through `execute_code`.
const SMOKE_CODE: &str = "return await tools.listFiles({ path: \".\", recursive: false });";

/// Outcome of the pre-write smoke test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmokeVerdict {
    /// The model called `execute_code` and the snippet completed a `tools.*` host call.
    Passed {
        /// Host calls the executed snippet performed.
        host_calls: u32,
    },
    /// The endpoint did not prove it can run a bee; `reason` names the remedy.
    Failed {
        /// Human-readable failure reason (secret-free), including what to try instead.
        reason: String,
    },
}

impl SmokeVerdict {
    fn failed(reason: impl Into<String>) -> Self {
        Self::Failed {
            reason: reason.into(),
        }
    }
}

/// `tools.*` host for the smoke snippet: answers just enough for `listFiles` to complete
/// without touching a real workspace.
#[derive(Debug, Default)]
struct SmokeHostTools;

impl HostTools for SmokeHostTools {
    fn read_file(&self, req: ReadFileRequest) -> HostFuture<'_, serde_json::Value> {
        Box::pin(async move {
            Ok(serde_json::json!({ "path": req.path, "content": "", "notFound": true }))
        })
    }

    fn search_text(&self, req: SearchTextRequest) -> HostFuture<'_, serde_json::Value> {
        Box::pin(async move { Ok(serde_json::json!({ "query": req.query, "matches": [] })) })
    }

    fn list_files(&self, _req: ListFilesRequest) -> HostFuture<'_, serde_json::Value> {
        Box::pin(async move { Ok(serde_json::json!({ "files": [] })) })
    }

    fn read_skill(&self, req: ReadSkillRequest) -> HostFuture<'_, serde_json::Value> {
        Box::pin(async move { Ok(serde_json::json!({ "name": req.name, "body": "" })) })
    }

    fn read_spill(&self, req: ReadSpillRequest) -> HostFuture<'_, serde_json::Value> {
        Box::pin(async move { Ok(serde_json::json!({ "id": req.id, "content": "" })) })
    }

    fn apply_patch(&self, _req: ApplyPatchRequest) -> HostFuture<'_, serde_json::Value> {
        Box::pin(async move {
            Err(CodeModeError::HostToolError {
                tool: "tools.applyPatch".to_string(),
                message: "the smoke host is read-only".to_string(),
            })
        })
    }

    fn edit_file(&self, _req: EditFileRequest) -> HostFuture<'_, serde_json::Value> {
        Box::pin(async move {
            Err(CodeModeError::HostToolError {
                tool: "tools.editFile".to_string(),
                message: "the smoke host is read-only".to_string(),
            })
        })
    }

    fn run_preset(&self, _req: RunPresetRequest) -> HostFuture<'_, serde_json::Value> {
        Box::pin(async move {
            Err(CodeModeError::HostToolError {
                tool: "tools.runPreset".to_string(),
                message: "the smoke host runs no presets".to_string(),
            })
        })
    }

    fn git_show(&self, _req: GitShowRequest) -> HostFuture<'_, serde_json::Value> {
        Box::pin(async move {
            Err(CodeModeError::HostToolError {
                tool: "tools.gitShow".to_string(),
                message: "the smoke host cannot inspect git history".to_string(),
            })
        })
    }

    fn publish_pr(&self, _req: PublishPrRequest) -> HostFuture<'_, serde_json::Value> {
        Box::pin(async move {
            Err(CodeModeError::HostToolError {
                tool: "tools.publishPr".to_string(),
                message: "the smoke host cannot publish".to_string(),
            })
        })
    }
}

/// Runs one minimal smoke exchange against `config` and requires a *successful* `execute_code`
/// round-trip: the model must emit the tool call (plain text and `search_tools`-only answers
/// fail), and the returned snippet must execute in the real Code Mode sandbox, calling
/// `tools.*` at least once. Transport reuses [`LlmClient`] exactly as the agent loop does;
/// no second LLM call path is introduced here.
pub async fn smoke_test(
    config: &LlmClientConfig,
    workspace: &Path,
    timeout: Duration,
) -> SmokeVerdict {
    let mut config = config.clone();
    config.max_retries = 0;
    config.connect_timeout = config.connect_timeout.min(timeout);
    config.stream_idle_timeout = config.stream_idle_timeout.min(timeout);
    let client = match LlmClient::new(config) {
        Ok(client) => client,
        Err(err) => {
            return SmokeVerdict::failed(format!(
                "the endpoint configuration is invalid ({err}); check --llm-base-url and \
                 --llm-model, or re-run with --skip-smoke-test to write it anyway"
            ));
        }
    };
    let tools: Vec<serde_json::Value> =
        serde_json::from_str(&fixed_tool_schemas_json()).unwrap_or_default();
    let messages = vec![
        ChatMessage::System {
            content: "You are verifying a coding-agent endpoint. You must call the \
                      execute_code tool exactly once, with code that calls a host tool \
                      (for example tools.listFiles). Never answer this verification in \
                      plain text."
                .to_string(),
        },
        ChatMessage::User {
            content: format!(
                "Smoke test: call execute_code now with exactly this code: {SMOKE_CODE}"
            ),
            images: Vec::new(),
        },
    ];
    let completion = match tokio::time::timeout(
        timeout,
        client.stream_chat(&messages, &tools, &CancellationToken::new()),
    )
    .await
    {
        Ok(Ok(completion)) => completion,
        Ok(Err(LlmError::IdleTimeout(_))) => {
            return SmokeVerdict::failed(format!(
                "the endpoint did not answer within {timeout:?} (timed out); it may be slow, \
                 busy loading a model, or unreachable — try again, choose another model, or \
                 re-run with --skip-smoke-test to write anyway"
            ));
        }
        Ok(Err(LlmError::HttpStatus(status))) => {
            return SmokeVerdict::failed(format!(
                "the endpoint returned HTTP {status}; check the base URL and model name, or \
                 re-run with --skip-smoke-test to write anyway"
            ));
        }
        Ok(Err(LlmError::MissingApiKey(source))) => {
            return SmokeVerdict::failed(format!(
                "no API key was found at {source}; set that environment variable (its value \
                 is never written to the configuration) or point api_key_env elsewhere"
            ));
        }
        Ok(Err(err)) => {
            return SmokeVerdict::failed(format!(
                "the endpoint request failed ({err}); check --llm-base-url, or re-run with \
                 --skip-smoke-test to write anyway"
            ));
        }
        Err(_) => {
            return SmokeVerdict::failed(format!(
                "the smoke test timed out after {timeout:?}; the endpoint may be slow or \
                 unreachable — try another model or re-run with --skip-smoke-test"
            ));
        }
    };
    if completion.tool_calls.is_empty() {
        return SmokeVerdict::failed(
            "the model replied with plain text instead of calling execute_code; this \
             endpoint/model does not appear to support tool calling — choose a \
             tool-calling model or re-run with --skip-smoke-test to write anyway",
        );
    }
    let Some(call) = completion
        .tool_calls
        .iter()
        .find(|call| call.function.name == "execute_code")
    else {
        let names: Vec<&str> = completion
            .tool_calls
            .iter()
            .map(|call| call.function.name.as_str())
            .collect();
        return SmokeVerdict::failed(format!(
            "the model called {} but never execute_code; WorkBee bees only run through \
             Code Mode — choose a model that writes execute_code calls, or re-run with \
             --skip-smoke-test to write anyway",
            names.join(", ")
        ));
    };
    let code = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
        .ok()
        .and_then(|args| {
            args.get("code")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .filter(|code| !code.trim().is_empty());
    let Some(code) = code else {
        return SmokeVerdict::failed(
            "the model's execute_code call carried no usable `code`; it cannot write the \
             Code Mode snippet WorkBee requires — choose another model or re-run with \
             --skip-smoke-test to write anyway",
        );
    };
    let policy = match PolicyEngine::new(PolicyConfig::scout(workspace.to_path_buf())) {
        Ok(policy) => policy,
        Err(err) => {
            return SmokeVerdict::failed(format!(
                "the smoke workspace {} is unusable ({err})",
                workspace.display()
            ));
        }
    };
    let engine = CodeModeEngine::new(
        Arc::new(policy),
        Arc::new(SmokeHostTools),
        Arc::new(McpBridge::empty()),
    );
    match engine
        .execute_code(&ExecuteCodeRequest { code }, None, CancellationToken::new())
        .await
    {
        Ok(response) if response.host_calls > 0 => SmokeVerdict::Passed {
            host_calls: response.host_calls,
        },
        Ok(_) => SmokeVerdict::failed(
            "execute_code ran but never called a tools.* host tool; WorkBee bees must act \
             through tools.* calls inside Code Mode — choose another model or re-run with \
             --skip-smoke-test to write anyway",
        ),
        Err(err) => SmokeVerdict::failed(format!(
            "execute_code failed to complete ({err}); the model's Code Mode snippet was \
             rejected or errored in the sandbox — choose another model or re-run with \
             --skip-smoke-test to write anyway"
        )),
    }
}

fn run_smoke_sync(env: &EnvOverrides, llm: &LlmSetup) -> SmokeVerdict {
    let mut config = WorkbeeConfig::default();
    llm.apply(&mut config);
    let Some(endpoint) = config
        .llm
        .resolve(PolicyProfile::Scout, env.home_dir.as_deref())
    else {
        return SmokeVerdict::failed("no LLM endpoint resolved for the smoke test");
    };
    let client_config = LlmClientConfig::from_resolved(&endpoint);
    let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match crate::ops::block_on(smoke_test(&client_config, &workspace, SMOKE_TEST_TIMEOUT)) {
        Ok(verdict) => verdict,
        Err(err) => SmokeVerdict::failed(format!("could not run the smoke test: {err}")),
    }
}

/// Asks on the terminal whether to write the configuration despite a failed smoke test.
fn prompt_write_anyway() -> bool {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut output = std::io::stderr().lock();
    let _ = write!(output, "workbee: write the configuration anyway? [y/N]: ");
    let _ = output.flush();
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(_) => write_anyway_answer(&line),
        Err(_) => false,
    }
}

fn write_anyway_answer(answer: &str) -> bool {
    answer.trim().eq_ignore_ascii_case("y") || answer.trim().eq_ignore_ascii_case("yes")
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
            .prompt_missing_from(&mut input, &mut output, &EnvOverrides::default(), &[])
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
            .prompt_missing_from(&mut input, &mut output, &EnvOverrides::default(), &[])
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
            ..LlmSetup::default()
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
            ..LlmSetup::default()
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

    /// One-shot loopback HTTP server on a thread: answers each accepted connection with
    /// `response`, after recording the request head. Stops after `requests` connections.
    fn serve_canned(
        response: String,
        requests: usize,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for _ in 0..requests {
                let Ok((mut socket, _)) = listener.accept() else {
                    return;
                };
                let mut buf = vec![0u8; 64 * 1024];
                let mut seen = Vec::new();
                let mut head_end = None;
                let mut content_length = 0usize;
                loop {
                    let n = socket.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    seen.extend_from_slice(&buf[..n]);
                    if head_end.is_none()
                        && let Some(position) = seen.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        head_end = Some(position);
                        let head = String::from_utf8_lossy(&seen[..position]).to_string();
                        content_length = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                    }
                    if let Some(end) = head_end
                        && seen.len() >= end + 4 + content_length
                    {
                        break;
                    }
                }
                if let Some(end) = head_end {
                    let _ = tx.send(String::from_utf8_lossy(&seen[..end]).to_string());
                }
                let _ = socket.write_all(response.as_bytes());
                let _ = socket.flush();
            }
        });
        (format!("http://{addr}"), rx)
    }

    /// One-shot server that sends response headers promising a body, then stalls
    /// it for far longer than any probe timeout (the regression case for a
    /// gateway that answers `200` and never finishes the body).
    fn serve_hanging_headers() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            // Drain the request head so the write below is not racing a reset.
            let mut buf = vec![0u8; 64 * 1024];
            let mut seen = Vec::new();
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                match socket.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
            }
            let _ = socket.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                  content-length: 1024\r\nconnection: close\r\n\r\n",
            );
            let _ = socket.flush();
            std::thread::sleep(Duration::from_secs(30));
        });
        format!("http://{addr}")
    }

    fn http_response(content_type: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn detection_lists_models_from_fake_ollama_and_lm_studio_endpoints() {
        let body = r#"{"data":[{"id":"llama3.1"},{"id":"qwen2.5-coder"}]}"#;
        let (ollama_base, _rx) = serve_canned(http_response("application/json", body), 1);
        let (lm_base, _rx2) = serve_canned(
            http_response("application/json", r#"{"data":[{"id":"lm-model"}]}"#),
            1,
        );
        let (magpie_base, _rx0) = serve_canned(
            http_response(
                "application/json",
                r#"{"data":[{"id":"group/fast"},{"id":"magpie-model"},{"id":"group/strong"}]}"#,
            ),
            1,
        );
        let detected = crate::ops::block_on(detect_endpoints(
            &format!("{magpie_base}/v1"),
            &format!("{ollama_base}/v1"),
            &format!("{lm_base}/v1"),
        ))
        .expect("runtime");
        assert_eq!(detected.len(), 3);
        assert_eq!(detected[0].name, "Magpie");
        assert!(detected[0].error.is_none(), "{:?}", detected[0].error);
        assert_eq!(detected[0].models, ["magpie-model"]);
        assert_eq!(detected[0].route_groups, ["group/fast", "group/strong"]);
        assert_eq!(detected[1].name, "Ollama");
        assert!(detected[1].error.is_none(), "{:?}", detected[1].error);
        assert_eq!(detected[1].models, ["llama3.1", "qwen2.5-coder"]);
        assert_eq!(detected[2].models, ["lm-model"]);
    }

    #[test]
    fn env_key_presence_never_exposes_the_value() {
        let name = "WORKBEE_SMOKE_TEST_KEY_9F3K";
        let secret = "sk-smoke-secret-value-9f3k";
        // Presence is injected here so the test never mutates the process environment (and
        // never needs an unsafe set_var): the fake reports the unique name as set.
        let listed = present_api_key_env_vars_matching(|candidate| candidate == "OPENAI_API_KEY");
        assert_eq!(listed, ["OPENAI_API_KEY"]);
        assert!(!listed.join(",").contains(secret));
        // The real presence check only answers whether a name is set.
        assert!(env_var_is_set("PATH"));
        assert!(!env_var_is_set("WORKBEE_DEFINITELY_UNSET_VAR_9F3K"));

        // The written configuration names the variable; it never carries the value.
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        let env = env_for(&home);
        let llm = LlmSetup {
            base_url: Some("https://api.example.com/v1".to_string()),
            model: Some("some-model".to_string()),
            api_key_env: Some(name.to_string()),
            ..LlmSetup::default()
        };
        let outcome =
            initialise_with_llm(&env, Some(tmp.path().join("data")), false, &llm).expect("init");
        let raw = std::fs::read_to_string(&outcome.config_path).expect("config");
        assert!(raw.contains(name), "config names the variable: {raw}");
        assert!(
            !raw.contains(secret),
            "config must never carry the key value"
        );
    }

    #[test]
    fn per_role_preset_writes_valid_profile_tables() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        let env = env_for(&home);
        let llm = LlmSetup {
            base_url: Some("http://127.0.0.1:11434/v1".to_string()),
            api_key_env: None,
            preset: Some(InitPreset::PerRole),
            profiles: ProfileModels {
                scout: Some("cheap-explorer".to_string()),
                editor: Some("mid-coder".to_string()),
                verifier: Some("strict-reviewer".to_string()),
            },
            ..LlmSetup::default()
        };
        let outcome =
            initialise_with_llm(&env, Some(tmp.path().join("data")), false, &llm).expect("init");
        let raw = std::fs::read_to_string(&outcome.config_path).expect("config");
        for section in [
            "[llm.profiles.scout]",
            "[llm.profiles.editor]",
            "[llm.profiles.verifier]",
        ] {
            assert!(raw.contains(section), "{section} in:\n{raw}");
        }
        let loaded = WorkbeeConfig::load_with_env(&env).expect("config validate on reload");
        for (profile, expected) in [
            (PolicyProfile::Scout, "cheap-explorer"),
            (PolicyProfile::Editor, "mid-coder"),
            (PolicyProfile::Verifier, "strict-reviewer"),
        ] {
            let endpoint = loaded
                .config
                .llm
                .resolve(profile, Some(&home))
                .expect("endpoint");
            assert_eq!(endpoint.model, expected, "{profile:?}");
            assert_eq!(endpoint.base_url, "http://127.0.0.1:11434/v1");
        }
    }

    fn smoke_config(base_url: &str) -> LlmClientConfig {
        let config = LlmConfig {
            base_url: Some(base_url.to_string()),
            model: "smoke-model".to_string(),
            max_retries: 0,
            ..LlmConfig::default()
        };
        let endpoint = config
            .resolve(PolicyProfile::Scout, None)
            .expect("endpoint");
        LlmClientConfig::from_resolved(&endpoint)
    }

    #[test]
    fn smoke_test_fails_a_plain_text_endpoint_with_a_reason() {
        let chunk = serde_json::json!({
            "choices":[{"index":0,"delta":{"content":"hello, no tools here"},"finish_reason":"stop"}]
        });
        let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let (base, _rx) = serve_canned(http_response("text/event-stream", &body), 1);
        let tmp = tempdir().expect("tmp");
        let verdict = crate::ops::block_on(smoke_test(
            &smoke_config(&format!("{base}/v1")),
            tmp.path(),
            Duration::from_secs(10),
        ))
        .expect("runtime");
        match verdict {
            SmokeVerdict::Failed { reason } => {
                assert!(reason.contains("plain text"), "{reason}");
                assert!(reason.contains("tool calling"), "{reason}");
                assert!(reason.contains("--skip-smoke-test"), "{reason}");
            }
            SmokeVerdict::Passed { host_calls } => {
                panic!("plain text must fail the smoke test, passed with {host_calls} calls")
            }
        }
    }

    #[test]
    fn smoke_test_passes_a_correct_code_mode_call() {
        let arguments = serde_json::json!({ "code": SMOKE_CODE }).to_string();
        let chunk = serde_json::json!({
            "choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"execute_code","arguments":arguments}}]},"finish_reason":"tool_calls"}]
        });
        let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let (base, rx) = serve_canned(http_response("text/event-stream", &body), 1);
        let tmp = tempdir().expect("tmp");
        let verdict = crate::ops::block_on(smoke_test(
            &smoke_config(&format!("{base}/v1")),
            tmp.path(),
            Duration::from_secs(10),
        ))
        .expect("runtime");
        match verdict {
            SmokeVerdict::Passed { host_calls } => assert!(host_calls >= 1),
            SmokeVerdict::Failed { reason } => panic!("correct Code Mode call must pass: {reason}"),
        }
        let head = rx.recv().expect("captured request");
        assert!(head.contains("/v1/chat/completions"), "{head}");
    }

    #[test]
    fn a_missing_magpie_gateway_is_probed_with_a_short_timeout() {
        // A closed loopback port: no listener accepts, so every probe fails fast; the
        // Magpie leg must still be the first entry and the whole detection stay short.
        let dead = "http://127.0.0.1:1/v1";
        let started = std::time::Instant::now();
        let detected = crate::ops::block_on(detect_endpoints(dead, dead, dead)).expect("runtime");
        let elapsed = started.elapsed();
        assert_eq!(detected[0].name, "Magpie");
        assert!(detected.iter().all(|endpoint| endpoint.error.is_some()));
        assert!(
            elapsed < Duration::from_secs(1),
            "detection took {elapsed:?}"
        );
    }

    #[test]
    fn detection_times_out_when_a_gateway_stalls_after_headers() {
        // Regression: a gateway that sends 200 headers and then never completes
        // the body used to hang detection indefinitely, because only the
        // connect/idle timeouts were set and the body read had no deadline.
        let hanging = serve_hanging_headers();
        let dead = "http://127.0.0.1:1/v1";
        let started = std::time::Instant::now();
        let detected = crate::ops::block_on(detect_endpoints(&format!("{hanging}/v1"), dead, dead))
            .expect("runtime");
        let elapsed = started.elapsed();
        assert_eq!(detected[0].name, "Magpie");
        let error = detected[0]
            .error
            .as_deref()
            .expect("stalled leg is unreachable");
        assert!(error.contains("timed out"), "{error}");
        assert!(
            elapsed < Duration::from_secs(2),
            "detection took {elapsed:?}"
        );
    }

    #[test]
    fn a_stalled_leg_keeps_results_from_legs_that_answered() {
        // Regression: one stalled endpoint must not discard a healthy Magpie
        // gateway that already answered.
        let (magpie_base, _rx) = serve_canned(
            http_response(
                "application/json",
                r#"{"data":[{"id":"group/fast"},{"id":"m"}]}"#,
            ),
            1,
        );
        let hanging = serve_hanging_headers();
        let dead = "http://127.0.0.1:1/v1";
        let started = std::time::Instant::now();
        let detected = crate::ops::block_on(detect_endpoints(
            &format!("{magpie_base}/v1"),
            dead,
            &format!("{hanging}/v1"),
        ))
        .expect("runtime");
        let elapsed = started.elapsed();
        assert_eq!(detected[0].name, "Magpie");
        assert!(detected[0].error.is_none(), "{:?}", detected[0].error);
        assert_eq!(detected[0].models, ["m"]);
        assert_eq!(detected[0].route_groups, ["group/fast"]);
        let stalled = detected[2]
            .error
            .as_deref()
            .expect("stalled leg is unreachable");
        assert!(stalled.contains("timed out"), "{stalled}");
        assert!(
            elapsed < Duration::from_secs(2),
            "detection took {elapsed:?}"
        );
    }

    #[test]
    fn magpie_url_override_requires_an_http_scheme() {
        assert_eq!(
            validated_magpie_base_url("http://127.0.0.1:3425/v1").as_deref(),
            Some("http://127.0.0.1:3425/v1")
        );
        assert_eq!(
            validated_magpie_base_url("https://gateway.example.com/v1").as_deref(),
            Some("https://gateway.example.com/v1")
        );
        assert_eq!(validated_magpie_base_url("ftp://127.0.0.1:3425/v1"), None);
        assert_eq!(validated_magpie_base_url("127.0.0.1:3425/v1"), None);
        assert_eq!(validated_magpie_base_url("http://"), None);
        assert_eq!(validated_magpie_base_url(""), None);
    }

    #[test]
    fn non_interactive_llm_flags_write_a_valid_config_without_a_key_value() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        let env = env_for(&home);
        let key_file = tmp.path().join("llm.key");
        std::fs::write(&key_file, "dummy-key-value-must-not-leak\n").expect("write key file");
        let llm = LlmSetup {
            base_url: Some("http://127.0.0.1:3425/v1".to_string()),
            model: Some("group/fast".to_string()),
            api_key_file: Some(key_file.clone()),
            protocol: Some(workbee_core::llm_config::LlmProtocol::OpenAiResponses),
            profiles: ProfileModels {
                scout: Some("group/fast".to_string()),
                editor: None,
                verifier: Some("group/strong".to_string()),
            },
            json: true,
            ..LlmSetup::default()
        };
        let outcome =
            initialise_with_llm(&env, Some(tmp.path().join("data")), false, &llm).expect("init");
        let raw = std::fs::read_to_string(&outcome.config_path).expect("config");
        assert!(raw.contains("protocol = \"openai_responses\""), "{raw}");
        assert!(raw.contains("[llm.profiles.scout]"), "{raw}");
        assert!(raw.contains("[llm.profiles.verifier]"), "{raw}");
        assert!(!raw.contains("dummy-key-value-must-not-leak"), "{raw}");
        let loaded = WorkbeeConfig::load_with_env(&env).expect("config validate on reload");
        assert_eq!(
            loaded.config.llm.protocol_for(PolicyProfile::Scout),
            workbee_core::llm_config::LlmProtocol::OpenAiResponses
        );
        let scout = loaded
            .config
            .llm
            .resolve(PolicyProfile::Scout, Some(&home))
            .expect("scout endpoint");
        assert_eq!(scout.model, "group/fast");
        let verifier = loaded
            .config
            .llm
            .resolve(PolicyProfile::Verifier, Some(&home))
            .expect("verifier endpoint");
        assert_eq!(verifier.model, "group/strong");
    }

    #[test]
    fn magpie_prompt_offers_the_plugin_and_direct_paths_in_order() {
        let detected = vec![DetectedEndpoint {
            name: "Magpie",
            base_url: "http://127.0.0.1:3425/v1".to_string(),
            models: vec!["magpie-model".to_string()],
            route_groups: vec!["group/fast".to_string()],
            error: None,
        }];
        // Path 1 (recommended plugin): accepted as-is, no endpoint written by init.
        let mut input = std::io::Cursor::new(b"1\n".to_vec());
        let mut output = Vec::new();
        let llm = LlmSetup::default()
            .prompt_missing_from(&mut input, &mut output, &EnvOverrides::default(), &detected)
            .expect("plugin path");
        assert_eq!(llm.base_url, None);
        let questions = String::from_utf8(output).expect("questions are utf-8");
        assert!(
            questions.contains("magpie plugin add npm:magpie-agent-workbee"),
            "{questions}"
        );
        assert!(questions.contains("group/fast"), "{questions}");

        // Path 2 (direct gateway): base URL, model / route group, and the env key source.
        let mut input = std::io::Cursor::new(b"2\ngroup/strong\n\n\n".to_vec());
        let mut output = Vec::new();
        let llm = LlmSetup::default()
            .prompt_missing_from(&mut input, &mut output, &EnvOverrides::default(), &detected)
            .expect("direct path");
        assert_eq!(llm.base_url.as_deref(), Some("http://127.0.0.1:3425/v1"));
        assert_eq!(llm.model.as_deref(), Some("group/strong"));
        assert_eq!(
            llm.api_key_env.as_deref(),
            Some(workbee_core::ENV_WORKBEE_LLM_API_KEY)
        );
    }

    #[test]
    fn write_anyway_only_accepts_an_explicit_yes() {
        assert!(write_anyway_answer("y\n"));
        assert!(write_anyway_answer("YES"));
        assert!(!write_anyway_answer("\n"));
        assert!(!write_anyway_answer("no"));
        assert!(!write_anyway_answer("yep, later"));
    }
}
