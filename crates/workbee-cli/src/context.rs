//! Configuration, storage, and broker launcher shared by every `workbee` mode.
//!
//! The published artifact is a single executable, so no mode may assume a separate
//! `workbee-broker` binary exists. [`RuntimeContext::launcher`] therefore injects a spawner that
//! re-executes *this* executable with `--broker`, and the ACP shim, the Orchestrator MCP server,
//! and the daemon all share that one `broker.lock`-arbitrated start path.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use workbee_broker::broker::runtime_paths_from_env;
use workbee_broker::{BrokerLauncher, BrokerSpawner, ProcessSpawner, RuntimePaths};
use workbee_core::{
    CoreError, EnvOverrides, LoadedConfig, ManagedMcpReport, StorageLayout, WorkbeeConfig,
};

/// Argument that turns this executable into the broker daemon.
pub const BROKER_FLAG: &str = "--broker";

/// Loaded configuration paired with its validated storage layout.
#[derive(Debug)]
pub struct RuntimeContext {
    loaded: LoadedConfig,
    layout: StorageLayout,
}

impl RuntimeContext {
    /// Loads `config.toml` and validates `data_dir` (including the macOS `/Volumes/` mount check).
    ///
    /// `data_dir` overrides `WORKBEE_DATA_DIR`; both override `storage.data_dir`.
    pub fn load(data_dir: Option<PathBuf>) -> Result<Self, CoreError> {
        let mut env = EnvOverrides::from_process_env();
        if let Some(data_dir) = data_dir {
            env.workbee_data_dir = Some(data_dir);
        }
        let loaded = WorkbeeConfig::load_with_env(&env)?;
        let layout = resolve_layout(&loaded)?;
        Ok(Self { loaded, layout })
    }

    /// Builds a context from already-resolved parts (tests and embedders).
    #[cfg(test)]
    pub fn from_parts(loaded: LoadedConfig, layout: StorageLayout) -> Self {
        Self { loaded, layout }
    }

    /// Returns the parsed `config.toml` (or the built-in defaults).
    pub fn config(&self) -> &WorkbeeConfig {
        &self.loaded.config
    }

    /// Returns the source path of `config.toml`, when one was resolved.
    pub fn config_path(&self) -> Option<&Path> {
        self.loaded.config_path.as_deref()
    }

    /// Environment variables that replaced a value from `config.toml`.
    pub fn env_overrides(&self) -> &[&'static str] {
        &self.loaded.env_overrides
    }

    /// Fingerprint of the effective configuration (see [`LoadedConfig::fingerprint`]).
    pub fn fingerprint(&self) -> String {
        self.loaded.fingerprint()
    }

    /// Returns the validated storage layout.
    pub fn layout(&self) -> &StorageLayout {
        &self.layout
    }

    /// Returns the directory Magpie's Library writes, when one could be resolved.
    pub fn managed_dir(&self) -> Option<&Path> {
        self.loaded.managed_dir.as_deref()
    }

    /// What the managed MCP import contributed, for `doctor`.
    pub fn mcp_import(&self) -> &ManagedMcpReport {
        &self.loaded.mcp_import
    }

    /// Returns the runtime IPC directory (`WORKBEE_RUNTIME_DIR` or `/tmp/workbee-<uid>`).
    pub fn runtime(&self) -> RuntimePaths {
        runtime_paths_from_env()
    }

    /// Builds a launcher whose spawner re-executes this executable as `workbee --broker`.
    pub fn launcher(&self) -> io::Result<BrokerLauncher> {
        Ok(BrokerLauncher::new(self.runtime())
            .with_spawner(self_spawner()?)
            .with_expected_fingerprint(self.fingerprint()))
    }
}

fn resolve_layout(loaded: &LoadedConfig) -> Result<StorageLayout, CoreError> {
    StorageLayout::resolve(
        loaded.raw_data_dir.clone(),
        loaded.config.storage.on_missing_data_dir,
        loaded.config.storage.retention.clone(),
    )
}

/// Returns the spawner shared by every client mode.
///
/// [`ProcessSpawner::default`] launches a separate `workbee-broker` program, which a single-binary
/// install does not ship; every mode therefore spawns `current_exe()` with [`BROKER_FLAG`].
pub fn self_spawner() -> io::Result<Arc<dyn BrokerSpawner>> {
    Ok(Arc::new(self_process_spawner()?))
}

/// Returns the concrete self-exec spawner so callers can inspect its program and arguments.
pub fn self_process_spawner() -> io::Result<ProcessSpawner> {
    Ok(ProcessSpawner::new(
        std::env::current_exe()?,
        [BROKER_FLAG.to_string()],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spawner_reuses_the_current_executable_with_the_broker_flag() {
        let spawner = self_process_spawner().expect("current executable");
        assert_eq!(spawner.program(), std::env::current_exe().expect("exe"));
        assert!(
            spawner.program().is_absolute(),
            "must exec an absolute path"
        );
        assert_eq!(spawner.args(), [BROKER_FLAG.to_string()]);
    }

    #[test]
    fn the_broker_flag_is_not_the_default_process_spawner() {
        // Guards the regression this task exists to prevent: the stock spawner launches a
        // `workbee-broker` program that a single-binary install does not have.
        assert_eq!(BROKER_FLAG, "--broker");
        let stock = ProcessSpawner::default();
        assert_eq!(stock.program(), Path::new("workbee-broker"));
        assert!(stock.args().is_empty());
    }

    #[test]
    fn a_context_keeps_the_loaded_config_and_layout_together() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut config = WorkbeeConfig::default();
        config.storage.data_dir = Some(tmp.path().join("data"));
        let layout = StorageLayout::resolve(
            config.storage.data_dir.clone().expect("data dir"),
            config.storage.on_missing_data_dir,
            config.storage.retention.clone(),
        )
        .expect("layout");
        let loaded = LoadedConfig {
            config: config.clone(),
            config_path: Some(tmp.path().join("config.toml")),
            raw_data_dir: layout.data_dir().to_path_buf(),
            managed_dir: None,
            mcp_import: ManagedMcpReport::default(),
            env_overrides: Vec::new(),
        };
        let context = RuntimeContext::from_parts(loaded, layout.clone());
        assert_eq!(context.config(), &config);
        assert_eq!(context.layout(), &layout);
        assert_eq!(
            context.config_path(),
            Some(tmp.path().join("config.toml").as_path())
        );
    }
}
