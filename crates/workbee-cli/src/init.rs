//! `workbee init`: write `config.toml` and prepare the selected `data_dir`.
//!
//! The command never silently replaces an existing configuration: an existing file is reported and
//! preserved unless `--force` is given, because the file also carries this host's safety ceilings.
//! The `data_dir` is validated through [`StorageLayout::resolve`] *before* anything is created, so
//! an unmounted external volume cannot produce directories on the system disk.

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

/// Runs `workbee init` against the process environment.
pub fn run(data_dir: Option<PathBuf>, force: bool) -> ExitCode {
    match initialise(&EnvOverrides::from_process_env(), data_dir, force) {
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
pub fn initialise(
    env: &EnvOverrides,
    data_dir: Option<PathBuf>,
    force: bool,
) -> Result<InitOutcome, InitError> {
    initialise_with_checker(env, data_dir, force, &SystemMountChecker)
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
    checker: &dyn MountChecker,
) -> Result<InitOutcome, InitError> {
    let home = env.home_dir.as_deref().ok_or(InitError::MissingHomeDir)?;
    let config_path = resolve_config_path(env, home)?;

    let config = WorkbeeConfig::default();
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

    let mut config = config;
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
         # [acp] sets what an ACP client that sends no `_meta.workbee` starts with. Launch flags\n\
         # (--default-profile, --max-profile, --scope-to-cwd, --keep-worktree) override it per\n\
         # registration. For editor turns over a generic client, set scope_to_cwd and\n\
         # keep_worktree to true so writes are allowed under the cwd and survive the turn.\n\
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
}
