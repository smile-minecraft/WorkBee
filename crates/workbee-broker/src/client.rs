//! IPC client and single-instance broker launcher shared by the ACP shim and MCP server.
//!
//! A shim never starts a second daemon when another shim is already bringing one up: spawning is
//! serialised by the advisory lock on `<runtime_dir>/broker.lock`, and the lock is held until the
//! socket accepts a connection.
//!
//! [`BrokerClient`] multiplexes one UDS connection: a background reader matches responses to
//! their requests by `id` and forwards pushed events, so a long `get_status(wait: true)` never
//! blocks a `cancel_session` or an event read on the same connection.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::broker::ENV_WORKBEE_RUNTIME_DIR;
use crate::error::BrokerError;
use crate::protocol::{
    BrokerInfoParams, BrokerInfoResult, CancelSessionParams, CancelSessionResult, EventFrame,
    GetStatusParams, GetStatusResult, ListSessionsParams, ListSessionsResult, Request, RequestBody,
    Response, ServerFrame, ShutdownParams, ShutdownResult, SpawnSessionParams, SpawnSessionResult,
    SubscribeEventsParams, SubscribeEventsResult, encode_frame,
};
use crate::runtime::{RuntimePaths, SingleInstanceLock};

/// Default budget for a spawned broker to start accepting connections.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Default interval between connection attempts while waiting for startup.
pub const DEFAULT_CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Strategy used by [`BrokerLauncher`] to start a daemon process.
pub trait BrokerSpawner: fmt::Debug + Send + Sync {
    /// Starts the daemon with `runtime` as its IPC endpoint.
    fn spawn(&self, runtime: &RuntimePaths) -> Result<(), BrokerError>;
}

/// Default spawner that launches the `workbee-broker` executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpawner {
    program: PathBuf,
    args: Vec<String>,
}

impl ProcessSpawner {
    /// Uses an explicit executable and argument list.
    pub fn new(program: impl Into<PathBuf>, args: impl IntoIterator<Item = String>) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().collect(),
        }
    }

    /// Returns the executable path.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Returns the fixed arguments passed to the executable.
    pub fn args(&self) -> &[String] {
        &self.args
    }
}

impl Default for ProcessSpawner {
    fn default() -> Self {
        Self::new("workbee-broker", [])
    }
}

impl BrokerSpawner for ProcessSpawner {
    fn spawn(&self, runtime: &RuntimePaths) -> Result<(), BrokerError> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .env(ENV_WORKBEE_RUNTIME_DIR, runtime.dir())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // The broker outlives the client that happened to start it. A harness that spawns the ACP
        // shim detached (PGID = PID) tears its scope down with `kill(-pgid, SIGTERM)`, so a broker
        // left in the client's process group dies with an unrelated client's session and every
        // other client on the same broker fails. `process_group(0)` starts the daemon in its own
        // process group, which keeps that signal group-scoped to the client alone.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let child = command.spawn().map_err(|source| {
            BrokerError::SpawnFailed(format!("{}: {source}", self.program.display()))
        })?;
        // Dropping `Child` does not detach anything: the daemon owns its own lifetime (it exits on
        // idle or on an explicit shutdown), and this handle is dropped only so the launcher never
        // blocks on a process that is supposed to outlive it.
        drop(child);
        Ok(())
    }
}

/// Outcome of one serialized spawn attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnAttempt {
    /// This caller started the daemon and must hold the lock until the socket is live.
    Started,
    /// A daemon is already reachable on the socket.
    AlreadyRunning,
    /// Another caller is starting the daemon; this caller must only wait for the socket.
    Starting,
}

/// Starts a broker on demand and hands callers an IPC client.
#[derive(Debug, Clone)]
pub struct BrokerLauncher {
    runtime: RuntimePaths,
    spawner: Arc<dyn BrokerSpawner>,
    startup_timeout: Duration,
    poll_interval: Duration,
    expected_fingerprint: Option<String>,
    fingerprint_checked: Arc<std::sync::atomic::AtomicBool>,
}

impl BrokerLauncher {
    /// Uses the runtime paths from `WORKBEE_RUNTIME_DIR` (or `/tmp/workbee-<uid>`).
    pub fn from_env() -> Self {
        Self::new(crate::broker::runtime_paths_from_env())
    }

    /// Builds a launcher for `runtime` with the default process spawner.
    pub fn new(runtime: RuntimePaths) -> Self {
        Self {
            runtime,
            spawner: Arc::new(ProcessSpawner::default()),
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            poll_interval: DEFAULT_CONNECT_POLL_INTERVAL,
            expected_fingerprint: None,
            fingerprint_checked: Arc::default(),
        }
    }

    /// Compares the daemon's `configFingerprint` with `fingerprint` on the first connection and
    /// logs a warning when they differ.
    ///
    /// One daemon serves every client, so a second client with a different `config.toml` or
    /// different `WORKBEE_*` variables would otherwise silently run on the first client's
    /// settings.
    pub fn with_expected_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.expected_fingerprint = Some(fingerprint.into());
        self
    }

    async fn check_fingerprint(&self, client: &mut BrokerClient) {
        let Some(expected) = &self.expected_fingerprint else {
            return;
        };
        if self.fingerprint_checked.swap(true, Ordering::SeqCst) {
            return;
        }
        match client.broker_info().await {
            Ok(info) if info.config_fingerprint.as_deref() != Some(expected.as_str()) => {
                tracing::warn!(
                    broker_pid = info.pid,
                    "the running workbee broker was started with a different configuration than \
                     this client; run `workbee broker restart` to apply the current config.toml"
                );
            }
            Ok(_) => {}
            Err(err) => tracing::debug!(error = %err, "could not read the broker fingerprint"),
        }
    }

    /// Injects a spawner (tests, embedded runtimes, alternate executables).
    pub fn with_spawner(mut self, spawner: Arc<dyn BrokerSpawner>) -> Self {
        self.spawner = spawner;
        self
    }

    /// Overrides the startup timeout.
    pub fn with_startup_timeout(mut self, timeout: Duration) -> Self {
        self.startup_timeout = timeout;
        self
    }

    /// Overrides the connection poll interval.
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval.max(Duration::from_millis(1));
        self
    }

    /// Returns the runtime paths used by this launcher.
    pub fn runtime(&self) -> &RuntimePaths {
        &self.runtime
    }

    /// Tries to become the single shim responsible for starting the daemon.
    ///
    /// The returned lock must stay alive until the socket accepts a connection; callers that
    /// receive [`SpawnAttempt::Starting`] must not spawn again.
    pub fn try_spawn(&self) -> Result<(SpawnAttempt, Option<SingleInstanceLock>), BrokerError> {
        self.runtime.ensure_dir()?;
        let Some(lock) = SingleInstanceLock::try_acquire(self.runtime.lock_path())? else {
            return Ok((SpawnAttempt::Starting, None));
        };
        if self.runtime.socket_exists() {
            self.runtime.remove_socket()?;
        }
        self.spawner.spawn(&self.runtime)?;
        Ok((SpawnAttempt::Started, Some(lock)))
    }

    /// Connects to a live broker, starting one only when no shim has done so already.
    pub async fn connect_or_spawn(&self) -> Result<BrokerClient, BrokerError> {
        let mut client = self.connect_or_spawn_unchecked().await?;
        self.check_fingerprint(&mut client).await;
        Ok(client)
    }

    async fn connect_or_spawn_unchecked(&self) -> Result<BrokerClient, BrokerError> {
        if let Ok(client) = BrokerClient::connect(&self.runtime).await {
            return Ok(client);
        }

        let (_attempt, _lock) = self.try_spawn()?;
        let deadline = Instant::now() + self.startup_timeout;
        loop {
            match BrokerClient::connect(&self.runtime).await {
                Ok(client) => return Ok(client),
                Err(BrokerError::NotRunning) => {}
                Err(err) => return Err(err),
            }
            if Instant::now() >= deadline {
                if let Ok(reason) = std::fs::read_to_string(self.runtime.startup_error_path())
                    && !reason.trim().is_empty()
                {
                    return Err(BrokerError::SpawnFailed(format!(
                        "broker exited during startup: {}",
                        reason.trim()
                    )));
                }
                return Err(BrokerError::StartupTimeout(self.startup_timeout));
            }
            tokio::time::sleep(self.poll_interval).await;
        }
    }
}

/// Responses awaited by in-flight requests, keyed by request id.
type PendingResponses = std::sync::Mutex<HashMap<u64, oneshot::Sender<Response>>>;

/// Removes a request from the pending table when its future is dropped before the response.
struct PendingGuard {
    id: u64,
    pending: Arc<PendingResponses>,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        lock_pending(&self.pending).remove(&self.id);
    }
}

fn lock_pending(
    pending: &PendingResponses,
) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Response>>> {
    pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Line-delimited JSON client for one UDS connection.
///
/// The connection is full duplex: requests are written through a serialised writer while one
/// background reader resolves each response by `id` and queues pushed events. Every method takes
/// `&self`, so one client can be shared by concurrent tasks.
#[derive(Debug)]
pub struct BrokerClient {
    writer: tokio::sync::Mutex<OwnedWriteHalf>,
    pending: Arc<PendingResponses>,
    events: tokio::sync::Mutex<mpsc::UnboundedReceiver<EventFrame>>,
    next_id: AtomicU64,
    reader: JoinHandle<()>,
}

impl BrokerClient {
    /// Connects to the broker socket at `runtime`, failing when none is listening.
    pub async fn connect(runtime: &RuntimePaths) -> Result<Self, BrokerError> {
        let stream = UnixStream::connect(runtime.socket_path())
            .await
            .map_err(|_| BrokerError::NotRunning)?;
        let (read_half, write_half) = stream.into_split();
        let pending: Arc<PendingResponses> = Arc::default();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let reader = tokio::spawn(read_loop(read_half, Arc::clone(&pending), event_tx));
        Ok(Self {
            writer: tokio::sync::Mutex::new(write_half),
            pending,
            events: tokio::sync::Mutex::new(event_rx),
            next_id: AtomicU64::new(1),
            reader,
        })
    }

    /// Connects and spawns the broker when necessary.
    pub async fn connect_or_spawn(launcher: &BrokerLauncher) -> Result<Self, BrokerError> {
        launcher.connect_or_spawn().await
    }

    /// Sends one typed request and waits for its matching response.
    pub async fn request<T: DeserializeOwned>(&self, body: RequestBody) -> Result<T, BrokerError> {
        self.send(body).await?.into_result()
    }

    /// Writes one request frame and resolves with the response carrying its id.
    async fn send(&self, body: RequestBody) -> Result<Response, BrokerError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = encode_frame(&Request::new(id, body))?;
        let (tx, rx) = oneshot::channel();
        lock_pending(&self.pending).insert(id, tx);
        let _guard = PendingGuard {
            id,
            pending: Arc::clone(&self.pending),
        };

        {
            let mut writer = self.writer.lock().await;
            writer.write_all(&frame).await.map_err(broker_gone)?;
            writer.flush().await.map_err(broker_gone)?;
        }

        rx.await.map_err(|_| BrokerError::NotRunning)
    }

    /// Starts one session and returns the admission receipt immediately.
    pub async fn spawn_session(
        &self,
        params: SpawnSessionParams,
    ) -> Result<SpawnSessionResult, BrokerError> {
        self.request(RequestBody::SpawnSession(Box::new(params)))
            .await
    }

    /// Reads session state, optionally waiting for a settle condition.
    ///
    /// With `wait: true` this future stays pending until the condition or timeout settles, while
    /// the same client keeps serving other requests and events.
    pub async fn get_status(
        &self,
        params: GetStatusParams,
    ) -> Result<GetStatusResult, BrokerError> {
        self.request(RequestBody::GetStatus(params)).await
    }

    /// Answers one outstanding publish confirmation ask (`false` never pushes).
    pub async fn respond_publish_pr_confirmation(
        &self,
        confirmation_id: &str,
        approved: bool,
    ) -> Result<(), BrokerError> {
        let _: serde_json::Value = self
            .request(RequestBody::RespondPublishPrConfirmation(
                crate::protocol::RespondPublishPrConfirmationParams {
                    confirmation_id: confirmation_id.to_string(),
                    approved,
                },
            ))
            .await?;
        Ok(())
    }

    /// Cancels sessions and optionally removes their worktrees.
    pub async fn cancel_session(
        &self,
        params: CancelSessionParams,
    ) -> Result<CancelSessionResult, BrokerError> {
        self.request(RequestBody::CancelSession(params)).await
    }

    /// Subscribes the current connection to session lifecycle events.
    pub async fn subscribe_events(
        &self,
        params: SubscribeEventsParams,
    ) -> Result<SubscribeEventsResult, BrokerError> {
        self.request(RequestBody::SubscribeEvents(params)).await
    }

    /// Reads the broker's immutable status snapshot (never mutates broker state).
    pub async fn broker_info(&self) -> Result<BrokerInfoResult, BrokerError> {
        self.request(RequestBody::BrokerInfo(BrokerInfoParams {}))
            .await
    }

    /// Lists retained sessions (`list_sessions`).
    pub async fn list_sessions(
        &self,
        params: ListSessionsParams,
    ) -> Result<ListSessionsResult, BrokerError> {
        self.request(RequestBody::ListSessions(params)).await
    }

    /// Asks the daemon to stop (`shutdown`).
    pub async fn shutdown(&self, params: ShutdownParams) -> Result<ShutdownResult, BrokerError> {
        self.request(RequestBody::Shutdown(params)).await
    }

    /// Returns the next streamed event frame.
    pub async fn next_event(&self) -> Result<EventFrame, BrokerError> {
        let mut events = self.events.lock().await;
        events.recv().await.ok_or(BrokerError::NotRunning)
    }
}

impl Drop for BrokerClient {
    fn drop(&mut self) {
        // Without this the reader task would keep the socket half alive after the client is gone.
        self.reader.abort();
    }
}

/// Maps a write failure on an established connection to "the broker is gone".
///
/// A daemon that exited mid-request leaves a half-closed socket: the write then fails with `EPIPE`
/// or `ECONNRESET`, which is not a filesystem fault and must not be reported as `I/O error at
/// <broker socket>`. Clients report this as [`BrokerError::NotRunning`] so every face (ACP, MCP,
/// CLI) can say the broker stopped instead of surfacing an opaque transport error.
fn broker_gone(source: std::io::Error) -> BrokerError {
    match source.kind() {
        std::io::ErrorKind::BrokenPipe
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::ConnectionAborted
        | std::io::ErrorKind::NotConnected => BrokerError::NotRunning,
        _ => BrokerError::io("<broker socket>", source),
    }
}

/// Reads frames until the peer closes, resolving requests and queueing events.
async fn read_loop(
    read_half: OwnedReadHalf,
    pending: Arc<PendingResponses>,
    events: mpsc::UnboundedSender<EventFrame>,
) {
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => match crate::protocol::decode_server_frame(line.trim_end()) {
                Ok(ServerFrame::Response(response)) => {
                    let waiter = lock_pending(&pending).remove(&response.id);
                    if let Some(waiter) = waiter {
                        let _ = waiter.send(response);
                    }
                }
                Ok(ServerFrame::Event(event)) => {
                    if events.send(event).is_err() {
                        break;
                    }
                }
                Err(_) => {
                    if is_unknown_event_frame(line.trim_end()) {
                        tracing::debug!("ignoring an event type added by a newer broker");
                        continue;
                    }
                    break;
                }
            },
        }
    }
    // Dropping the pending senders wakes every waiter with `RecvError` (reported as
    // `NotRunning`), and dropping `events` ends `next_event`.
    lock_pending(&pending).clear();
}

/// Returns true for a well-formed event frame whose `type` is newer than this client knows.
///
/// The broker IPC enum is internally tagged and rejects unknown variants. Without this guard one
/// new event from a newer broker would tear down the whole client connection and clear pending
/// responses; skipping it keeps old clients and new brokers interoperable.
fn is_unknown_event_frame(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    if !value.get("id").is_none() || !value.get("result").is_none() || !value.get("error").is_none()
    {
        return false;
    }
    let Some(event_type) = value.get("type").and_then(serde_json::Value::as_str) else {
        return false;
    };
    !matches!(
        event_type,
        "sessionUpdate"
            | "agentProgress"
            | "toolCallStarted"
            | "toolCallFinished"
            | "agentThought"
            | "usageUpdate"
            | "brokerShutdown"
    )
}

/// Interpreters and shells that usually wrap the real orchestrator; [`local_caller`] looks one
/// process further up when the direct parent is one of them.
const WRAPPER_PROCESSES: &[&str] = &[
    "node", "bun", "deno", "python", "python3", "sh", "bash", "zsh", "fish", "env", "npx",
];

/// Builds the [`CallerInfo`] of this client process: its pid, the orchestrator that launched it,
/// and what the client announced in its handshake.
pub fn local_caller(
    kind: crate::protocol::CallerKind,
    client_name: Option<String>,
    client_version: Option<String>,
    label: Option<String>,
) -> crate::protocol::CallerInfo {
    let (parent_pid, parent_name) = launching_process();
    crate::protocol::CallerInfo {
        kind,
        client_name: client_name.filter(|name| !name.trim().is_empty()),
        client_version: client_version.filter(|version| !version.trim().is_empty()),
        pid: std::process::id(),
        parent_pid,
        parent_name,
        label: label.filter(|label| !label.trim().is_empty()),
    }
}

/// Parent process of this one, skipping a single wrapper such as `node` or `sh`. Cached: the
/// parent of a running process does not change.
fn launching_process() -> (Option<u32>, Option<String>) {
    static CACHE: std::sync::OnceLock<(Option<u32>, Option<String>)> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
            let parent = std::os::unix::process::parent_id();
            let Ok(mut system) = System::new() else {
                return (Some(parent), None);
            };
            let mut lookup = |pid: u32| {
                let pid = Pid::from_u32(pid);
                system.refresh_processes_specifics(
                    ProcessesToUpdate::Some(&[pid]),
                    true,
                    ProcessRefreshKind::nothing(),
                );
                system.process(pid).map(|process| {
                    (
                        process.name().to_string_lossy().into_owned(),
                        process.parent().map(Pid::as_u32),
                    )
                })
            };
            let Some((name, grandparent)) = lookup(parent) else {
                return (Some(parent), None);
            };
            if WRAPPER_PROCESSES.contains(&name.as_str())
                && let Some(grandparent) = grandparent.filter(|pid| *pid > 1)
                && let Some((outer, _)) = lookup(grandparent)
            {
                return (Some(grandparent), Some(format!("{outer} ({name})")));
            }
            (Some(parent), Some(name))
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tempfile::tempdir_in;

    /// Short-path tempdir for Unix-socket-length-sensitive tests: prefers `/tmp` (keeps UDS
    /// paths under the limit outside the sandbox), falls back to the default temp dir when
    /// `/tmp` is not writable (inside a sandbox).
    fn short_tempdir() -> std::io::Result<tempfile::TempDir> {
        match tempdir_in("/tmp") {
            Ok(dir) => Ok(dir),
            Err(_) => tempfile::tempdir(),
        }
    }

    #[derive(Debug, Default)]
    struct CountingSpawner {
        calls: AtomicUsize,
        delay: Duration,
    }

    impl BrokerSpawner for CountingSpawner {
        fn spawn(&self, _runtime: &RuntimePaths) -> Result<(), BrokerError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.delay);
            Ok(())
        }
    }

    fn short_runtime() -> (tempfile::TempDir, RuntimePaths) {
        let tmp = short_tempdir().expect("short /tmp test dir");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        (tmp, runtime)
    }

    #[test]
    fn concurrent_launchers_spawn_only_one_broker() {
        let (_tmp, runtime) = short_runtime();
        spawner_lock_probe(&runtime);
    }

    fn spawner_lock_probe(runtime: &RuntimePaths) {
        let spawner = Arc::new(CountingSpawner {
            calls: AtomicUsize::new(0),
            delay: Duration::from_millis(30),
        });
        let launcher = BrokerLauncher::new(runtime.clone()).with_spawner(spawner.clone());

        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    // `try_spawn` is safe to call from many threads: the OS lock is the arbiter.
                    let _ = launcher.try_spawn();
                });
            }
        });
        assert_eq!(spawner.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn process_spawner_exposes_injected_command() {
        let spawner = ProcessSpawner::new("/usr/bin/true", ["--flag".to_string()]);
        assert_eq!(spawner.program(), Path::new("/usr/bin/true"));
        assert_eq!(spawner.args(), ["--flag".to_string()]);
    }

    #[tokio::test]
    async fn connect_without_a_broker_reports_not_running() {
        let (_tmp, runtime) = short_runtime();
        runtime.ensure_dir().expect("runtime dir");
        let err = BrokerClient::connect(&runtime)
            .await
            .expect_err("no listener");
        assert!(matches!(err, BrokerError::NotRunning));
    }

    /// Reads one request line from `reader` and returns it decoded.
    async fn read_request(reader: &mut BufReader<OwnedReadHalf>) -> crate::protocol::Request {
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read request");
        crate::protocol::decode_request(line.trim_end()).expect("request frame")
    }

    #[tokio::test]
    async fn concurrent_requests_resolve_by_id_even_when_responses_arrive_out_of_order() {
        let (_tmp, runtime) = short_runtime();
        runtime.ensure_dir().expect("runtime dir");
        let listener = tokio::net::UnixListener::bind(runtime.socket_path()).expect("bind");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let first = read_request(&mut reader).await;
            let second = read_request(&mut reader).await;
            // Answer in reverse arrival order.
            for id in [second.id, first.id] {
                let response = Response::protocol_failure(id, "test", format!("response {id}"));
                write_half
                    .write_all(&encode_frame(&response).expect("encode"))
                    .await
                    .expect("write response");
                write_half.flush().await.expect("flush");
            }
        });

        let client = BrokerClient::connect(&runtime).await.expect("connect");
        let (first, second) = tokio::join!(
            client.request::<serde_json::Value>(RequestBody::BrokerInfo(BrokerInfoParams {})),
            client.request::<serde_json::Value>(RequestBody::BrokerInfo(BrokerInfoParams {})),
        );
        let first = first.expect_err("first request fails with its own response");
        let second = second.expect_err("second request fails with its own response");
        assert!(first.to_string().contains("response 1"), "{first}");
        assert!(second.to_string().contains("response 2"), "{second}");
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn events_pushed_before_a_response_stay_available_to_next_event() {
        use crate::protocol::{BrokerShutdown, Event, ShutdownReason};

        let (_tmp, runtime) = short_runtime();
        runtime.ensure_dir().expect("runtime dir");
        let listener = tokio::net::UnixListener::bind(runtime.socket_path()).expect("bind");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let request = read_request(&mut reader).await;
            let event = EventFrame::new(Event::BrokerShutdown(BrokerShutdown {
                reason: ShutdownReason::Idle,
            }));
            write_half
                .write_all(&encode_frame(&event).expect("encode event"))
                .await
                .expect("write event");
            let response = Response::protocol_failure(request.id, "test", "after the event");
            write_half
                .write_all(&encode_frame(&response).expect("encode response"))
                .await
                .expect("write response");
            write_half.flush().await.expect("flush");
        });

        let client = BrokerClient::connect(&runtime).await.expect("connect");
        let error = client
            .request::<serde_json::Value>(RequestBody::BrokerInfo(BrokerInfoParams {}))
            .await
            .expect_err("the response is an error");
        assert!(error.to_string().contains("after the event"), "{error}");
        let frame = client.next_event().await.expect("the event is queued");
        assert!(matches!(
            frame.event,
            Event::BrokerShutdown(BrokerShutdown {
                reason: ShutdownReason::Idle
            })
        ));
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn unknown_event_types_from_a_newer_broker_are_skipped_not_fatal() {
        use crate::protocol::{BrokerShutdown, Event, ShutdownReason};

        let (_tmp, runtime) = short_runtime();
        runtime.ensure_dir().expect("runtime dir");
        let listener = tokio::net::UnixListener::bind(runtime.socket_path()).expect("bind");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let request = read_request(&mut reader).await;
            // An event type only a newer broker knows: same envelope, unknown tag.
            let unknown = format!(
                "{{\"protocolVersion\":{},\"type\":\"futureSandboxAction\",\"payload\":{{}}}}\n",
                crate::protocol::PROTOCOL_VERSION
            );
            write_half
                .write_all(unknown.as_bytes())
                .await
                .expect("write unknown event");
            let event = EventFrame::new(Event::BrokerShutdown(BrokerShutdown {
                reason: ShutdownReason::Idle,
            }));
            write_half
                .write_all(&encode_frame(&event).expect("encode event"))
                .await
                .expect("write known event");
            let response =
                Response::protocol_failure(request.id, "test", "after the unknown event");
            write_half
                .write_all(&encode_frame(&response).expect("encode response"))
                .await
                .expect("write response");
            write_half.flush().await.expect("flush");
        });

        let client = BrokerClient::connect(&runtime).await.expect("connect");
        let error = client
            .request::<serde_json::Value>(RequestBody::BrokerInfo(BrokerInfoParams {}))
            .await
            .expect_err("the response is an error");
        assert!(
            error.to_string().contains("after the unknown event"),
            "{error}"
        );
        // The unknown frame was skipped and the following known event still arrived.
        let frame = client
            .next_event()
            .await
            .expect("the known event is queued");
        assert!(matches!(
            frame.event,
            Event::BrokerShutdown(BrokerShutdown {
                reason: ShutdownReason::Idle
            })
        ));
        server.await.expect("server task");
    }
}
