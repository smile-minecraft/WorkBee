//! `workbee-broker` daemon entry point.
//!
//! Owns the UDS endpoint, single-instance lifecycle, scheduler, cache, worktree GC, and the real
//! Agent Loop runner. The LLM endpoint and API key environment variable are configurable through
//! `WORKBEE_LLM_BASE_URL`, `WORKBEE_LLM_MODEL`, and `WORKBEE_LLM_API_KEY`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use workbee_broker::protocol::SessionOutcome;
use workbee_broker::{
    AgentLoopConfig, AgentLoopRunner, Broker, BrokerConfig, BrokerError, DynSessionRunner,
    RuntimePaths, SessionMeter, SessionRunner, SessionTask,
};
use workbee_core::{EnvOverrides, StorageLayout, WorkbeeConfig};

/// Runner used when the LLM endpoint is not configured; reports `runner_unavailable` instead of
/// silently pretending a session ran.
#[derive(Debug)]
struct UnconfiguredAgentLoop;

impl SessionRunner for UnconfiguredAgentLoop {
    async fn run(
        &self,
        _task: SessionTask,
        _meter: Arc<SessionMeter>,
    ) -> Result<SessionOutcome, BrokerError> {
        Err(BrokerError::RunnerUnavailable)
    }
}

#[derive(Debug, Default)]
struct Args {
    data_dir: Option<PathBuf>,
    runtime_dir: Option<PathBuf>,
    idle_timeout_secs: Option<u64>,
    no_idle_exit: bool,
    ram_check_interval_ms: Option<u64>,
    worktree_gc_interval_secs: Option<u64>,
    no_worktree_gc: bool,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut args = Self::default();
        let mut raw = std::env::args().skip(1);
        while let Some(flag) = raw.next() {
            match flag.as_str() {
                "--data-dir" => args.data_dir = Some(need_value(&mut raw, "--data-dir")?),
                "--runtime-dir" => args.runtime_dir = Some(need_value(&mut raw, "--runtime-dir")?),
                "--idle-timeout-secs" => {
                    args.idle_timeout_secs = Some(parse_value(&mut raw, "--idle-timeout-secs")?);
                }
                "--no-idle-exit" => args.no_idle_exit = true,
                "--ram-check-interval-ms" => {
                    args.ram_check_interval_ms =
                        Some(parse_value(&mut raw, "--ram-check-interval-ms")?);
                }
                "--worktree-gc-interval-secs" => {
                    args.worktree_gc_interval_secs =
                        Some(parse_value(&mut raw, "--worktree-gc-interval-secs")?);
                }
                "--no-worktree-gc" => args.no_worktree_gc = true,
                "--help" | "-h" => {
                    println!("{}", usage());
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(args)
    }
}

fn need_value<I: Iterator<Item = String>>(args: &mut I, flag: &str) -> Result<PathBuf, String> {
    let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
    Ok(PathBuf::from(value))
}

fn parse_value<I, T>(args: &mut I, flag: &str) -> Result<T, String>
where
    I: Iterator<Item = String>,
    T: std::str::FromStr,
{
    let raw = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
    raw.parse::<T>()
        .map_err(|_| format!("{flag} needs a number, got '{raw}'"))
}

fn usage() -> &'static str {
    "usage: workbee-broker [--data-dir DIR] [--runtime-dir DIR] [--idle-timeout-secs N]\n\
     [--no-idle-exit] [--ram-check-interval-ms N] [--worktree-gc-interval-secs N]\n\
     [--no-worktree-gc]"
}

/// Wires the real Agent Loop. A configured `WORKBEE_LLM_BASE_URL` enables it; otherwise the daemon
/// keeps serving IPC and reports `runner_unavailable` for spawns instead of inventing results.
fn build_runner(
    config: &WorkbeeConfig,
    layout: &StorageLayout,
    scheduler: Arc<workbee_broker::Scheduler>,
    cache: Arc<workbee_broker::ReadCache>,
    events: tokio::sync::broadcast::Sender<workbee_broker::protocol::EventFrame>,
) -> Arc<dyn DynSessionRunner> {
    if std::env::var(workbee_broker::WORKBEE_LLM_BASE_URL_ENV)
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
    {
        let loop_config = AgentLoopConfig::new(config.clone(), layout.clone());
        Arc::new(AgentLoopRunner::new(loop_config, scheduler, cache, events))
    } else {
        Arc::new(UnconfiguredAgentLoop)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse().map_err(|err| {
        eprintln!("{err}\n{}", usage());
        err
    })?;

    let mut env = EnvOverrides::from_process_env();
    if let Some(data_dir) = args.data_dir {
        env.workbee_data_dir = Some(data_dir);
    }
    let loaded = WorkbeeConfig::load_with_env(&env)?;
    let layout = StorageLayout::resolve(
        loaded.raw_data_dir,
        loaded.config.storage.on_missing_data_dir,
        loaded.config.storage.retention.clone(),
    )?;
    layout.ensure_dirs()?;

    let mut config = BrokerConfig::new(layout.clone()).with_workbee_config(&loaded.config);
    if let Some(runtime_dir) = args.runtime_dir {
        config = config.with_runtime(RuntimePaths::new(runtime_dir));
    }
    if args.no_idle_exit {
        config = config.with_idle_timeout(None);
    } else if let Some(secs) = args.idle_timeout_secs {
        config = config.with_idle_timeout(Some(Duration::from_secs(secs.max(1))));
    }
    if let Some(millis) = args.ram_check_interval_ms {
        config = config.with_ram_check_interval(Duration::from_millis(millis.max(1)));
    }
    if args.no_worktree_gc {
        config = config.with_worktree_gc_interval(None);
    } else if let Some(secs) = args.worktree_gc_interval_secs {
        config = config.with_worktree_gc_interval(Some(Duration::from_secs(secs.max(1))));
    }

    let events = tokio::sync::broadcast::channel(256).0;
    let scheduler = Arc::new(workbee_broker::Scheduler::new(
        config.limits.max_io_concurrency,
        config.limits.max_exec_concurrency,
        Arc::new(workbee_broker::RamGate::new(
            Arc::new(workbee_broker::SysinfoProbe::default()),
            config.limits.min_free_ram_ratio,
        )),
    ));
    let cache = Arc::new(workbee_broker::ReadCache::new(config.cache_bytes));

    let broker = Broker::builder(config)
        .runner(build_runner(
            &loaded.config,
            &layout,
            Arc::clone(&scheduler),
            Arc::clone(&cache),
            events.clone(),
        ))
        .scheduler(scheduler)
        .cache(cache)
        .event_sender(events)
        .build()?;
    let stop = broker.shutdown_token();

    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            stop.cancel();
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        stop.cancel();
    });

    broker.run().await?;
    Ok(())
}
