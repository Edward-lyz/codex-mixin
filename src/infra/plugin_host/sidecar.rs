//! Isolated child-process runner for Node.js native plugins using multiplexed
//! NDJSON JSON-RPC 2.0 over private stdin/stdout pipes.
//!
//! Each plugin runs in its own isolated child process with an owner-only data
//! directory, receives only its own namespace settings and secrets, and is
//! evicted automatically after a short `IDLE_TTL` so on-demand Node.js
//! sidecars do not linger in the background.

mod fetch;
pub(crate) use fetch::FetchRequest;
mod negotiated;
mod observer_ledger;
pub use negotiated::preflight;
pub(crate) use negotiated::preflight_with_state;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, anyhow, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::platform::{
    apply_safe_plugin_env, ensure_owner_only_dir, prepare_background_tokio_command,
};
use crate::plugin::PluginRuntimeKind;

use super::store::{
    CredentialCommit, CredentialSnapshot, LoadedPlugin, MAX_AUTH_SESSION_BYTES,
    credential_snapshot, effective_settings, load_plugin_secrets, now_ms, remove_credential,
    replace_credential, try_lock_auth_transaction, update_plugin_secrets,
};

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// On-demand sidecars exit quickly once their work is done: the reaper runs
/// every 10s, so an idle child is reclaimed between 15s and 25s.
const IDLE_TTL_MS: u64 = 15 * 1000;
const IDLE_REAP_INTERVAL: Duration = Duration::from_secs(10);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 8 * 1024;
/// Bounded reverse-call (plugin -> host) diagnostics for API 1.1 connections only.
const MAX_REVERSE_ID_BYTES: usize = 64;
const ENDED_CALL_IDS: usize = 64;
const PLUGIN_LOG_WINDOW_MS: u64 = 60_000;
const PLUGIN_LOG_WINDOW_MAX: usize = 60;
const MAX_CREDENTIAL_SLOT_BYTES: usize = 128;
const MAX_AUTH_LEASE_ID_BYTES: usize = 64;
/// Reporting TTL advertised to the plugin for one load payload. It bounds that
/// payload only and does not extend or define the activation lifetime.
const REPORT_LOAD_TTL_MS: u64 = 300_000;
/// Bounded queue shared by host calls and reverse replies, drained by one stdin writer task.
const STDIN_QUEUE: usize = 64;
/// Upper bound for one complete RPC frame write so a stalled child cannot pin the writer forever.
const STDIN_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Fixed whitelist of diagnostic codes `host.log@1` callers may record. Any other
/// message text is never persisted; it collapses to the generic `plugin_log` code.
const PLUGIN_LOG_CODES: &[&str] = &[
    "auth_expired",
    "credential_missing",
    "plugin_log",
    "quota_unavailable",
    "rate_limited",
    "request_failed",
    "sync_failed",
];

type PendingMap = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// A complete line for the single plugin stdin writer. Host calls carry a liveness
/// flag and deadline so a queued request is skipped once its caller stopped waiting.
enum StdinItem {
    Request {
        line: String,
        live: Arc<AtomicBool>,
        deadline_ms: u64,
    },
    Reply(String),
    Notification(String),
}

impl StdinItem {
    fn into_live_line(self) -> Option<String> {
        match self {
            Self::Request {
                line,
                live,
                deadline_ms,
            } => (live.load(Ordering::Acquire) && now_ms() < deadline_ms).then_some(line),
            Self::Reply(line) | Self::Notification(line) => Some(line),
        }
    }
}

/// Pipe state shared by the stdin writer, stdout router and reverse handlers so any
/// fatal write or read failure marks the connection dead and wakes every pending call.
struct Connection {
    pending: PendingMap,
    broken: AtomicBool,
    child: Mutex<Child>,
}

impl Connection {
    fn is_broken(&self) -> bool {
        self.broken.load(Ordering::Acquire)
    }

    fn mark_broken(&self) {
        let mut pending = std_lock(&self.pending);
        self.broken.store(true, Ordering::Release);
        pending.clear();
    }

    /// Registers a pending response slot only while the pipe is still usable, under
    /// the same lock `mark_broken` uses so no waiter is inserted after it cleared.
    fn register(&self, id: u64, tx: oneshot::Sender<Result<Value, String>>) -> anyhow::Result<()> {
        let mut pending = std_lock(&self.pending);
        if self.is_broken() {
            anyhow::bail!("native plugin connection closed");
        }
        pending.insert(id, tx);
        Ok(())
    }

    async fn fail(&self) {
        self.mark_broken();
        let mut child = self.child.lock().await;
        let _ = child.start_kill();
    }
}

/// Keeps a handle out of the idle reaper from `acquire` until the caller's RPC
/// completes (or is cancelled), refreshing `last_used_ms` on drop.
pub(crate) struct SidecarLease(Arc<SidecarHandle>);

impl SidecarLease {
    fn acquire(handle: Arc<SidecarHandle>) -> Self {
        handle.in_flight.fetch_add(1, Ordering::AcqRel);
        handle.last_used_ms.store(now_ms(), Ordering::Relaxed);
        Self(handle)
    }

    fn handle(&self) -> &SidecarHandle {
        &self.0
    }
}

impl Drop for SidecarLease {
    fn drop(&mut self) {
        self.0.last_used_ms.store(now_ms(), Ordering::Relaxed);
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

fn std_lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Binding for one in-flight host -> plugin call; `live` is cleared when the call ends.
#[derive(Clone)]
struct ActiveCall {
    scope: String,
    method: String,
    deadline_ms: u64,
    live: Arc<AtomicBool>,
    commit_gate: Arc<StdMutex<()>>,
    auth_key: Option<String>,
    cli_progress: Option<tokio::sync::watch::Sender<CliProgress>>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct CliProgress {
    pub done: u64,
    pub total: Option<u64>,
}

struct CallBinding<'a> {
    id: &'a str,
    scope: &'a str,
    cli_progress: Option<tokio::sync::watch::Sender<CliProgress>>,
}

/// One held host auth transaction. Dropping the lease drops the OS lock file, which
/// releases the same `auth-transactions/<plugin>.<key>` mutex `auth.refresh` uses.
struct AuthLease {
    call_id: String,
    key: String,
    snapshot: CredentialSnapshot,
    _file: std::fs::File,
}

/// A lease is checked out of the shared map while its store write runs under the
/// held OS lock, so the map mutex is never held across disk IO. The placeholder
/// keeps the lease identity visible: concurrent same-lease operations conflict and
/// cancellation or unlock cannot be followed by the write reviving the lease.
enum AuthLeaseSlot {
    Held(AuthLease),
    Writing { call_id: String, key: String },
}

impl AuthLeaseSlot {
    fn call_id(&self) -> &str {
        match self {
            Self::Held(lease) => &lease.call_id,
            Self::Writing { call_id, .. } => call_id,
        }
    }
}

/// Per-connection state for bounded API 1.1 reverse calls. Absent on 1.0 handles.
struct ReverseState {
    root: PathBuf,
    plugin: LoadedPlugin,
    active: StdMutex<HashMap<String, ActiveCall>>,
    ended: StdMutex<VecDeque<String>>,
    auth_leases: StdMutex<HashMap<String, AuthLeaseSlot>>,
    log_window: StdMutex<VecDeque<u64>>,
    /// Current activation identity for this connection; absent unless the formal gateway activated it.
    activation: StdMutex<Option<ActivationBinding>>,
    permits: Arc<tokio::sync::Semaphore>,
    conn: Arc<Connection>,
    replies: mpsc::Sender<StdinItem>,
}

#[derive(Clone)]
struct ActivationBinding {
    id: String,
    provider_id: String,
    install_revision: String,
    grant_revision: String,
    accounts: Vec<String>,
}

/// Unbinds the in-flight `call_id` as soon as the host call completes or is cancelled.
struct ActiveCallGuard<'a> {
    handle: &'a SidecarHandle,
    call_id: String,
}

impl Drop for ActiveCallGuard<'_> {
    fn drop(&mut self) {
        self.handle.end_call(&self.call_id);
    }
}

/// Removes a pending response slot when the caller returns, times out or is cancelled.
struct PendingGuard<'a> {
    handle: &'a SidecarHandle,
    id: u64,
    live: Arc<AtomicBool>,
    active: Option<ActiveCallGuard<'a>>,
    cancel_id: Option<String>,
    queued: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
        let unanswered = std_lock(&self.handle.conn.pending)
            .remove(&self.id)
            .is_some();
        // Revoke reverse-call effects before asking the handler to stop.
        drop(self.active.take());
        if unanswered
            && self.queued
            && let Some(call_id) = &self.cancel_id
        {
            let line = json!({"jsonrpc":"2.0","method":"plugin.cancelled",
                "params":{"call_id":call_id}})
            .to_string();
            let _ = self.handle.stdin.try_send(StdinItem::Notification(line));
        }
    }
}

struct ReverseError {
    jsonrpc_code: i64,
    code: &'static str,
    message: String,
    retryable: bool,
}

impl ReverseError {
    fn new(jsonrpc_code: i64, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            jsonrpc_code,
            code,
            message: message.into(),
            retryable: false,
        }
    }
}

struct SidecarHandle {
    v2: bool,
    supports_cancel: AtomicBool,
    permits: tokio::sync::Semaphore,
    fingerprint: String,
    stdin: mpsc::Sender<StdinItem>,
    conn: Arc<Connection>,
    reverse: Option<Arc<ReverseState>>,
    next_id: AtomicU64,
    last_used_ms: AtomicU64,
    in_flight: AtomicU64,
    stderr_tail: Arc<StdMutex<Vec<u8>>>,
    writer_task: tokio::task::AbortHandle,
    router_task: tokio::task::AbortHandle,
}

impl Drop for SidecarHandle {
    fn drop(&mut self) {
        // Without an explicit shutdown, abort the pipe tasks so they release the
        // child handle and stdin pipe instead of keeping the child alive forever.
        self.conn.mark_broken();
        self.writer_task.abort();
        self.router_task.abort();
    }
}

impl SidecarHandle {
    async fn spawn(
        root: &Path,
        plugin: &LoadedPlugin,
        fingerprint: String,
    ) -> anyhow::Result<Arc<Self>> {
        ensure!(
            plugin.manifest.runtime.kind == PluginRuntimeKind::NodeStdio,
            "plugin `{}` does not use node_stdio runtime",
            plugin.manifest.id
        );
        let entry = plugin
            .manifest
            .runtime
            .entry
            .as_deref()
            .context("node_stdio plugin is missing runtime.entry")?;
        let entry_path = plugin.dir.join(entry);
        ensure!(
            entry_path.is_file(),
            "plugin `{}` entry file not found: {}",
            plugin.manifest.id,
            entry_path.display()
        );
        let data_dir = plugin.data_dir.clone();
        let approved_bundle = plugin
            .record
            .plan
            .as_ref()
            .map(|plan| (plugin.dir.clone(), plan.bundle_digest.clone()));
        tokio::task::spawn_blocking(move || {
            if let Some((dir, digest)) = approved_bundle {
                ensure!(
                    super::store::bundle_digest(&dir)? == digest,
                    "stale_plan: installed plugin bundle has changed"
                );
            }
            ensure_owner_only_dir(&data_dir)
        })
        .await??;
        let (node, _) = super::ensure_plugin_node(root).await.context(
            "Node.js 18 or newer is required to run node_stdio native plugins and could not be downloaded automatically",
        )?;
        let mut command = Command::new(node);
        prepare_background_tokio_command(&mut command);
        apply_safe_plugin_env(&mut command);
        command
            .current_dir(&plugin.dir)
            // Resolve argv[1] from the child's cwd so ESM main checks agree
            // with import.meta.url even when a parent directory is a symlink.
            // The dot prefix also keeps a leading dash out of Node's options.
            .arg(Path::new(".").join(entry))
            .env("MIXIN_PLUGIN_ID", &plugin.manifest.id)
            .env("MIXIN_PLUGIN_VERSION", &plugin.manifest.version)
            .env("MIXIN_PLUGIN_DATA_DIR", &plugin.data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .with_context(|| format!("spawn native plugin `{}`", plugin.manifest.id))?;
        let stdin_io = child.stdin.take().context("plugin child missing stdin")?;
        let stdout = child.stdout.take().context("plugin child missing stdout")?;
        let stderr = child.stderr.take().context("plugin child missing stderr")?;

        let pending: PendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let stderr_tail = Arc::new(StdMutex::new(Vec::<u8>::new()));
        spawn_stderr_drain(stderr, Arc::clone(&stderr_tail));
        let conn = Arc::new(Connection {
            pending,
            broken: AtomicBool::new(false),
            child: Mutex::new(child),
        });
        let (stdin, queue) = mpsc::channel::<StdinItem>(STDIN_QUEUE);
        let writer_task = spawn_stdin_writer(stdin_io, queue, Arc::clone(&conn));
        let v2 = plugin.manifest.schema_version == 2;
        let reverse = (v2 && plugin.activation().is_ok_and(|a| a.api.minor >= 1)).then(|| {
            Arc::new(ReverseState {
                root: root.to_path_buf(),
                plugin: plugin.clone(),
                active: StdMutex::new(HashMap::new()),
                ended: StdMutex::new(VecDeque::new()),
                auth_leases: StdMutex::new(HashMap::new()),
                log_window: StdMutex::new(VecDeque::new()),
                activation: StdMutex::new(None),
                permits: Arc::new(tokio::sync::Semaphore::new(
                    negotiated::MAX_REVERSE_IN_FLIGHT,
                )),
                conn: Arc::clone(&conn),
                replies: stdin.clone(),
            })
        });
        let router_task = spawn_stdout_router(stdout, v2, reverse.clone(), Arc::clone(&conn));

        Ok(Arc::new(Self {
            v2,
            supports_cancel: AtomicBool::new(false),
            permits: tokio::sync::Semaphore::new(negotiated::MAX_IN_FLIGHT),
            fingerprint,
            stdin,
            conn,
            reverse,
            next_id: AtomicU64::new(1),
            last_used_ms: AtomicU64::new(now_ms()),
            in_flight: AtomicU64::new(0),
            stderr_tail,
            writer_task,
            router_task,
        }))
    }

    async fn is_alive(&self) -> bool {
        !self.conn.is_broken() && matches!(self.conn.child.lock().await.try_wait(), Ok(None))
    }

    fn is_idle_expired(&self) -> bool {
        self.in_flight.load(Ordering::Relaxed) == 0
            && now_ms().saturating_sub(self.last_used_ms.load(Ordering::Relaxed)) > IDLE_TTL_MS
    }

    fn begin_call(
        &self,
        call_id: &str,
        scope: String,
        method: String,
        deadline_ms: u64,
        auth_key: Option<String>,
        cli_progress: Option<tokio::sync::watch::Sender<CliProgress>>,
    ) -> ActiveCallGuard<'_> {
        if let Some(reverse) = &self.reverse {
            std_lock(&reverse.active).insert(
                call_id.to_owned(),
                ActiveCall {
                    scope,
                    method,
                    deadline_ms,
                    live: Arc::new(AtomicBool::new(true)),
                    commit_gate: Arc::new(StdMutex::new(())),
                    auth_key,
                    cli_progress,
                },
            );
        }
        ActiveCallGuard {
            handle: self,
            call_id: call_id.to_owned(),
        }
    }

    fn end_call(&self, call_id: &str) {
        if let Some(reverse) = &self.reverse {
            let call = std_lock(&reverse.active).remove(call_id);
            if let Some(call) = call {
                // Linearize cancellation with the credential commit's final liveness
                // check and write. The gate is only taken at that commit point, never
                // while waiting for state or secret file locks.
                let _commit = std_lock(&call.commit_gate);
                call.live.store(false, Ordering::Release);
            }
            // Releasing the lease drops its lock file, so a cancelled, timed-out or
            // failed host call never leaves a credential transaction locked.
            std_lock(&reverse.auth_leases).retain(|_, slot| slot.call_id() != call_id);
            let mut ended = std_lock(&reverse.ended);
            ended.push_back(call_id.to_owned());
            while ended.len() > ENDED_CALL_IDS {
                ended.pop_front();
            }
        }
    }

    /// Kill and reap the child explicitly so evicted sidecars never linger as
    /// zombies until the whole process exits.
    async fn shutdown(&self) {
        if let Some(reverse) = &self.reverse {
            *std_lock(&reverse.activation) = None;
            std_lock(&reverse.auth_leases).clear();
        }
        self.conn.mark_broken();
        let mut child = self.conn.child.lock().await;
        let _ = child.start_kill();
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, child.wait()).await;
    }

    /// Clears the per-connection activation identity if it is still the caller's.
    fn revoke_activation(&self, activation_id: &str) -> bool {
        let Some(reverse) = &self.reverse else {
            return false;
        };
        let mut binding = std_lock(&reverse.activation);
        if binding
            .as_ref()
            .is_some_and(|current| current.id == activation_id)
        {
            *binding = None;
            drop(binding);
            std_lock(&reverse.auth_leases).clear();
            return true;
        }
        false
    }

    fn activation_is_absent_or(&self, activation_id: &str) -> bool {
        let Some(reverse) = &self.reverse else {
            return true;
        };
        let binding = std_lock(&reverse.activation);
        binding
            .as_ref()
            .is_none_or(|current| current.id == activation_id)
    }

    /// Synchronous fallback used when an activation is dropped without an async stop.
    fn terminate_now(&self) {
        self.conn.mark_broken();
        if let Ok(mut child) = self.conn.child.try_lock() {
            let _ = child.start_kill();
        }
        self.writer_task.abort();
        self.router_task.abort();
    }

    async fn send_activation_notification(&self, params: &Value) -> anyhow::Result<()> {
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": "plugin.activated",
            "params": params,
        }))?;
        ensure!(
            !self.v2 || line.len() < MAX_LINE_BYTES,
            "plugin activation notification exceeds frame budget"
        );
        let sent = tokio::time::timeout(
            STDIN_WRITE_TIMEOUT,
            self.stdin.send(StdinItem::Notification(line)),
        )
        .await;
        if !matches!(sent, Ok(Ok(()))) {
            self.conn.fail().await;
            anyhow::bail!("native plugin pipe is not accepting activation");
        }
        Ok(())
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        binding: Option<CallBinding<'_>>,
    ) -> anyhow::Result<Value> {
        let deadline = tokio::time::Instant::now() + timeout;
        let deadline_ms = now_ms().saturating_add(timeout.as_millis() as u64);
        let auth_key = params
            .get("auth_key")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let _permit = if self.v2 {
            Some(
                tokio::time::timeout_at(deadline, self.permits.acquire())
                    .await
                    .context("plugin call capacity timeout")??,
            )
        } else {
            None
        };
        // Bind the reverse-call scope only once this call holds a parent permit; the
        // guards reclaim the binding on normal return, timeout, cancel and EOF.
        let active = binding.and_then(|binding| {
            self.reverse.as_ref().map(|_| {
                self.begin_call(
                    binding.id,
                    binding.scope.to_owned(),
                    method.to_owned(),
                    deadline_ms,
                    auth_key,
                    binding.cli_progress,
                )
            })
        });
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        ensure!(
            !self.v2 || line.len() < MAX_LINE_BYTES,
            "plugin request exceeds frame budget"
        );
        self.conn
            .register(id, tx)
            .with_context(|| format!("send RPC `{method}` to native plugin"))?;
        let live = Arc::new(AtomicBool::new(true));
        let cancel_id = params["call_id"]
            .as_str()
            .filter(|_| self.supports_cancel.load(Ordering::Acquire))
            .map(str::to_owned);
        let mut pending = PendingGuard {
            handle: self,
            id,
            live: Arc::clone(&live),
            active,
            cancel_id,
            queued: false,
        };
        let item = StdinItem::Request {
            line,
            live,
            deadline_ms,
        };
        match tokio::time::timeout_at(deadline, self.stdin.send(item)).await {
            Ok(Ok(())) => pending.queued = true,
            Ok(Err(_)) => anyhow::bail!("native plugin pipe closed while sending `{method}`"),
            Err(_) => anyhow::bail!("plugin stdin queue overloaded sending `{method}`"),
        }
        self.last_used_ms.store(now_ms(), Ordering::Relaxed);
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(Ok(value))) => {
                self.last_used_ms.store(now_ms(), Ordering::Relaxed);
                Ok(value)
            }
            Ok(Ok(Err(message))) if self.v2 => Err(serde_json::from_str::<
                crate::plugin::negotiation::RpcFault,
            >(&message)
            .map(anyhow::Error::new)
            .unwrap_or_else(|_| anyhow!("invalid plugin RPC error"))),
            Ok(Ok(Err(message))) => Err(anyhow!("{message}")),
            Ok(Err(_)) => {
                let detail = if self.v2 {
                    String::new()
                } else {
                    self.stderr_snapshot()
                };
                if detail.is_empty() {
                    Err(anyhow!(
                        "native plugin closed pipe while handling `{method}`"
                    ))
                } else {
                    Err(anyhow!(
                        "native plugin exited while handling `{method}`: {detail}"
                    ))
                }
            }
            Err(_) => Err(anyhow!(
                "native plugin timed out after {}s handling `{method}`",
                timeout.as_secs()
            )),
        }
    }

    fn stderr_snapshot(&self) -> String {
        self.stderr_tail
            .lock()
            .ok()
            .map(|buf| String::from_utf8_lossy(&buf).trim().to_owned())
            .unwrap_or_default()
    }
}

async fn write_rpc_line(stdin: &mut ChildStdin, line: &str) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(line.len() + 1);
    frame.extend_from_slice(line.as_bytes());
    frame.push(b'\n');
    stdin.write_all(&frame).await?;
    stdin.flush().await
}

/// The only task allowed to write plugin stdin. A timed-out or failed write leaves
/// an unknown frame boundary, so the pipe is marked broken, every pending call is
/// released and the child is killed instead of letting another line corrupt it.
fn spawn_stdin_writer(
    mut stdin: ChildStdin,
    mut queue: mpsc::Receiver<StdinItem>,
    conn: Arc<Connection>,
) -> tokio::task::AbortHandle {
    tokio::spawn(async move {
        while let Some(item) = queue.recv().await {
            if conn.is_broken() {
                break;
            }
            let Some(line) = item.into_live_line() else {
                continue;
            };
            let written =
                tokio::time::timeout(STDIN_WRITE_TIMEOUT, write_rpc_line(&mut stdin, &line)).await;
            if !matches!(written, Ok(Ok(()))) {
                conn.fail().await;
                break;
            }
        }
        conn.mark_broken();
    })
    .abort_handle()
}

fn spawn_stderr_drain(mut stderr: tokio::process::ChildStderr, tail: Arc<StdMutex<Vec<u8>>>) {
    tokio::spawn(async move {
        let mut chunk = [0u8; 1024];
        while let Ok(read) = stderr.read(&mut chunk).await {
            if read == 0 {
                break;
            }
            if let Ok(mut buf) = tail.lock() {
                let overflow = (buf.len() + read).saturating_sub(MAX_STDERR_BYTES);
                if overflow > 0 {
                    let drain = overflow.min(buf.len());
                    buf.drain(..drain);
                }
                let start = read.saturating_sub(MAX_STDERR_BYTES);
                buf.extend_from_slice(&chunk[start..read]);
            }
        }
    });
}

fn spawn_stdout_router(
    stdout: tokio::process::ChildStdout,
    v2: bool,
    reverse: Option<Arc<ReverseState>>,
    conn: Arc<Connection>,
) -> tokio::task::AbortHandle {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            if conn.is_broken() {
                break;
            }
            line.clear();
            let Ok(read) = read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES).await else {
                break;
            };
            if read == 0 {
                break;
            }
            let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            // Plugin -> host requests carry `method`; only negotiated API 1.1 connections
            // answer them. 1.0 and legacy schema 1 frames keep the original routing.
            if v2 && message.get("method").is_some() {
                if message["method"] == "plugin.cli_progress" && message.get("id").is_none() {
                    if let Some(reverse) = &reverse {
                        accept_cli_progress(reverse, &message);
                    }
                    continue;
                }
                if let Some(reverse) = &reverse
                    && dispatch_reverse(Arc::clone(reverse), message)
                {
                    break;
                }
                continue;
            }
            if v2
                && (message["jsonrpc"] != "2.0"
                    || message.get("result").is_some() == message.get("error").is_some())
            {
                continue;
            }
            let Some(id) = message.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let tx = std_lock(&conn.pending).remove(&id);
            if let Some(tx) = tx {
                let outcome = if v2 && let Some(error) = message.get("error") {
                    Err(negotiated::safe_error(error))
                } else {
                    parse_rpc_outcome(message)
                };
                let _ = tx.send(outcome);
            }
        }
        // Wake all remaining callers, kill an unusable child and retire reverse bindings.
        conn.fail().await;
        if let Some(reverse) = &reverse {
            close_calls_on_eof(reverse);
        }
    })
    .abort_handle()
}

fn accept_cli_progress(reverse: &ReverseState, message: &Value) {
    let params = &message["params"];
    let (Some(id), Some(done)) = (params["call_id"].as_str(), params["done"].as_u64()) else {
        return;
    };
    let total = params["total"].as_u64();
    if message["jsonrpc"] != "2.0"
        || total.is_some_and(|total| total < done)
        || (!params["total"].is_null() && total.is_none())
    {
        return;
    }
    let active = std_lock(&reverse.active);
    let Some(call) = active.get(id).filter(|call| {
        call.method == "auth.cli_install"
            && call.live.load(Ordering::Acquire)
            && now_ms() < call.deadline_ms
    }) else {
        return;
    };
    if let Some(progress) = &call.cli_progress {
        progress.send_if_modified(|current| {
            if done < current.done || (done == current.done && total == current.total) {
                return false;
            }
            *current = CliProgress { done, total };
            true
        });
    }
}

fn close_calls_on_eof(reverse: &ReverseState) {
    *std_lock(&reverse.activation) = None;
    std_lock(&reverse.auth_leases).clear();
    let calls: Vec<(String, ActiveCall)> = std_lock(&reverse.active).drain().collect();
    for (call_id, call) in calls {
        let _commit = std_lock(&call.commit_gate);
        call.live.store(false, Ordering::Release);
        drop(_commit);
        let mut ended = std_lock(&reverse.ended);
        ended.push_back(call_id);
        while ended.len() > ENDED_CALL_IDS {
            ended.pop_front();
        }
    }
}

/// Routes one plugin -> host request off the stdout reader task. Concurrency is
/// bounded by reverse permits; replies flow through a bounded queue drained by a
/// single writer task, so a busy or stalled child never spawns unbounded tasks
/// and never blocks the stdout router. Returns true when the queue is full: the
/// caller then fails the connection explicitly instead of dropping the reply.
fn dispatch_reverse(reverse: Arc<ReverseState>, message: Value) -> bool {
    let Some(id) = message
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("p:") && id.len() <= MAX_REVERSE_ID_BYTES)
        .map(str::to_owned)
    else {
        return false;
    };
    let call_id = message["params"]["call_id"].as_str().map(str::to_owned);
    let activation_id = message["params"]["activation_id"]
        .as_str()
        .map(str::to_owned);
    let Ok(permit) = Arc::clone(&reverse.permits).try_acquire_owned() else {
        let response = reverse_error(
            &id,
            &ReverseError {
                jsonrpc_code: -32000,
                code: "rate_limited",
                message: "too many concurrent host calls".into(),
                retryable: true,
            },
        );
        return !try_queue_reverse_reply(&reverse.replies, &response);
    };
    tokio::spawn(async move {
        let blocking_reverse = Arc::clone(&reverse);
        let outcome =
            tokio::task::spawn_blocking(move || handle_reverse(&blocking_reverse, &message))
                .await
                .unwrap_or_else(|_| {
                    Err(ReverseError::new(
                        -32000,
                        "unavailable",
                        "host call task failed",
                    ))
                });
        // A successful result is only delivered while the bound host call is still
        // waiting for it; anything else expires instead of reaching a stale caller.
        let live = match (&call_id, &activation_id) {
            (Some(_), None) => reverse_call_live(&reverse, call_id.as_deref()),
            (None, Some(_)) => reverse_activation_live(&reverse, activation_id.as_deref()),
            _ => false,
        };
        let outcome = match outcome {
            Ok(result) if live => Ok(result),
            Ok(_) => Err(ReverseError::new(
                -32000,
                "call_expired",
                "plugin call has expired",
            )),
            Err(error) => Err(error),
        };
        let response = match outcome {
            Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            Err(error) => reverse_error(&id, &error),
        };
        send_reverse_reply(&reverse, &response).await;
        drop(permit);
    });
    false
}

fn reverse_call_live(reverse: &ReverseState, call_id: Option<&str>) -> bool {
    let Some(call_id) = call_id else {
        return false;
    };
    let call = std_lock(&reverse.active).get(call_id).cloned();
    call.is_some_and(|call| call.live.load(Ordering::Acquire) && now_ms() < call.deadline_ms)
}

fn reverse_activation_live(reverse: &ReverseState, activation_id: Option<&str>) -> bool {
    let Some(activation_id) = activation_id else {
        return false;
    };
    let binding = std_lock(&reverse.activation);
    binding
        .as_ref()
        .is_some_and(|current| current.id == activation_id)
}

fn try_queue_reverse_reply(replies: &mpsc::Sender<StdinItem>, response: &Value) -> bool {
    serde_json::to_string(response)
        .ok()
        .is_some_and(|line| replies.try_send(StdinItem::Reply(line)).is_ok())
}

async fn send_reverse_reply(reverse: &ReverseState, response: &Value) {
    let Ok(line) = serde_json::to_string(response) else {
        reverse.conn.fail().await;
        return;
    };
    if reverse.conn.is_broken() {
        return;
    }
    let sent = tokio::time::timeout(
        STDIN_WRITE_TIMEOUT,
        reverse.replies.send(StdinItem::Reply(line)),
    )
    .await;
    if !matches!(sent, Ok(Ok(()))) {
        reverse.conn.fail().await;
    }
}

fn reverse_error(id: &str, error: &ReverseError) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":error.jsonrpc_code,"message":error.message,
        "data":{"code":error.code,"retryable":error.retryable}}})
}

fn handle_reverse(reverse: &ReverseState, message: &Value) -> Result<Value, ReverseError> {
    if message["jsonrpc"] != "2.0" {
        return Err(ReverseError::new(
            -32600,
            "invalid_input",
            "jsonrpc must be 2.0",
        ));
    }
    let method = message["method"]
        .as_str()
        .ok_or_else(|| ReverseError::new(-32600, "invalid_input", "method must be a string"))?;
    let params = message
        .get("params")
        .and_then(Value::as_object)
        .ok_or_else(|| ReverseError::new(-32602, "invalid_input", "params must be an object"))?;
    let has_call_id = params.contains_key("call_id");
    let has_activation_id = params.contains_key("activation_id");
    if has_call_id == has_activation_id {
        return Err(ReverseError::new(
            -32602,
            "invalid_input",
            "params must carry exactly one of call_id or activation_id",
        ));
    }
    if has_activation_id {
        return handle_activation_reverse(reverse, method, params);
    }
    let call_id = params
        .get("call_id")
        .and_then(Value::as_str)
        .ok_or_else(|| ReverseError::new(-32602, "invalid_input", "missing call_id"))?;
    let active = std_lock(&reverse.active).get(call_id).cloned();
    let Some(call) = active else {
        let ended = std_lock(&reverse.ended).iter().any(|id| id == call_id);
        return Err(if ended {
            ReverseError::new(-32000, "call_expired", "plugin call has ended")
        } else {
            ReverseError::new(
                -32000,
                "permission_denied",
                "call_id is not an in-flight host call",
            )
        });
    };
    if !call.live.load(Ordering::Acquire) || now_ms() >= call.deadline_ms {
        return Err(ReverseError::new(
            -32000,
            "call_expired",
            "plugin call has expired",
        ));
    }
    if crate::plugin::negotiation::report_capability(method).is_some() {
        return Err(ReverseError::new(
            -32000,
            "permission_denied",
            "reporting requires an activation identity",
        ));
    }
    if matches!(
        call.scope.as_str(),
        "auth.prompt"
            | "auth.validate"
            | "auth.authorize"
            | "auth.callback"
            | "auth.cancel_authorization"
            | "auth.import"
            | "auth.actions"
            | "auth.cli_installed"
            | "auth.cli_install"
    ) && (method.starts_with("host.auth.") || method == "host.credentials.status")
    {
        return Err(permission_denied(
            "authentication operations cannot access existing credentials",
        ));
    }
    let Some(capability) = host_capability(method) else {
        return Err(ReverseError::new(
            -32601,
            "missing_capability",
            format!("host method is not available: {method}"),
        ));
    };
    let accepted = reverse
        .plugin
        .activation()
        .map_err(|_| ReverseError::new(-32000, "permission_denied", "plugin is not active"))?
        .accepted
        .contains(capability);
    if !accepted {
        return Err(ReverseError::new(
            -32601,
            "missing_capability",
            format!("{capability} was not negotiated"),
        ));
    }
    // Recheck the install and grant revision for every reverse call.
    if reverse.plugin.check_current(&reverse.root).is_err() {
        std_lock(&reverse.auth_leases).clear();
        return Err(ReverseError::new(
            -32000,
            "permission_denied",
            "plugin activation is stale",
        ));
    }
    let result = match method {
        "host.log" => host_log(reverse, params, &call)?,
        "host.toast" => {
            let title = params
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let message = params
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let variant = params
                .get("variant")
                .and_then(Value::as_str)
                .unwrap_or("info");
            super::toasts::enqueue(
                &reverse.root,
                &reverse.plugin,
                title.to_owned(),
                message.to_owned(),
                variant,
            )
            .map_err(|err| report_error(&err))?;
            json!({"data":true})
        }
        "host.credentials.status" => host_credentials_status(reverse, params, &call.scope)?,
        "host.auth.lock" => host_auth_lock(reverse, params, &call, call_id)?,
        "host.auth.unlock" => host_auth_unlock(reverse, params, &call, call_id)?,
        "host.auth.set" => host_auth_set(reverse, params, &call, call_id)?,
        "host.auth.remove" => host_auth_remove(reverse, params, &call, call_id)?,
        _ => host_read(params, &call)?,
    };
    if !call.live.load(Ordering::Acquire) || now_ms() >= call.deadline_ms {
        return Err(ReverseError::new(
            -32000,
            "call_expired",
            "plugin call has expired",
        ));
    }
    Ok(result)
}

fn host_capability(method: &str) -> Option<&'static str> {
    match method {
        "host.log" => Some("host.log@1"),
        "host.toast" => Some("host.toast@1"),
        "host.credentials.status" => Some("host.credentials.status@1"),
        "host.read" => Some("host.read.usage_summary@1"),
        "host.auth.lock" | "host.auth.unlock" => Some("host.auth.lock@1"),
        "host.auth.set" => Some("host.auth.set@1"),
        "host.auth.remove" => Some("host.auth.remove@1"),
        _ => None,
    }
}

fn handle_activation_reverse(
    reverse: &ReverseState,
    method: &str,
    params: &serde_json::Map<String, Value>,
) -> Result<Value, ReverseError> {
    let Some(capability) = crate::plugin::negotiation::report_capability(method) else {
        return Err(ReverseError::new(
            -32000,
            "permission_denied",
            "activation identity is limited to reporting methods",
        ));
    };
    let activation_id = params
        .get("activation_id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ReverseError::new(-32602, "invalid_input", "activation_id must be a string")
        })?;
    let activation = reverse
        .plugin
        .activation()
        .map_err(|_| permission_denied("plugin is not active"))?;
    if reverse.plugin.manifest.schema_version != 2
        || reverse.plugin.manifest.runtime.kind != PluginRuntimeKind::NodeStdio
        || activation.api.minor < 1
    {
        return Err(permission_denied(
            "plugin does not support activation reporting",
        ));
    }
    let Some(provider_id) = reverse
        .plugin
        .manifest
        .capabilities
        .provider
        .as_ref()
        .map(|provider| provider.provider_id.as_str())
    else {
        return Err(permission_denied("plugin has no provider capability"));
    };
    if params.get("provider").and_then(Value::as_str) != Some(provider_id) {
        return Err(permission_denied("provider does not match this plugin"));
    }
    let binding = std_lock(&reverse.activation).clone();
    let Some(binding) = binding else {
        return Err(permission_denied("plugin activation is not active"));
    };
    if binding.id != activation_id
        || binding.provider_id != provider_id
        || binding.install_revision != activation.install_revision
        || binding.grant_revision != activation.grant_revision
    {
        return Err(permission_denied("plugin activation is not active"));
    }
    if !activation.accepted.contains(capability) {
        return Err(ReverseError::new(
            -32601,
            "missing_capability",
            format!("{capability} was not negotiated"),
        ));
    }
    if let Some(account) = params.get("account") {
        let account = account
            .as_str()
            .ok_or_else(|| permission_denied("invalid report account"))?;
        if !binding.accounts.iter().any(|allowed| allowed == account) {
            return Err(permission_denied(
                "report account is outside this activation scope",
            ));
        }
    }
    if reverse.plugin.check_current(&reverse.root).is_err() {
        return Err(permission_denied("plugin activation is stale"));
    }
    let params = Value::Object(params.clone());
    super::reports::record(&reverse.root, &reverse.plugin, method, &params)
        .map_err(|error| report_error(&error))
}

fn permission_denied(message: &'static str) -> ReverseError {
    ReverseError::new(-32000, "permission_denied", message)
}

fn report_error(error: &anyhow::Error) -> ReverseError {
    let text = error.to_string();
    let code = text.split(':').next().map(str::trim).unwrap_or_default();
    match code {
        "invalid_input" => ReverseError::new(-32602, "invalid_input", "invalid report request"),
        "permission_denied" => permission_denied("report was denied"),
        "conflict" => ReverseError::new(
            -32000,
            "conflict",
            "report conflicts with an existing event",
        ),
        "rate_limited" => ReverseError {
            retryable: true,
            ..ReverseError::new(-32000, "rate_limited", "report rate limit exceeded")
        },
        _ => ReverseError {
            retryable: true,
            ..ReverseError::new(-32000, "unavailable", "report storage is unavailable")
        },
    }
}

/// Maps caller text onto a fixed diagnostic code whitelist; arbitrary text never leaves the host.
fn plugin_log_code(message: &str) -> &'static str {
    PLUGIN_LOG_CODES
        .iter()
        .copied()
        .find(|code| *code == message)
        .unwrap_or("plugin_log")
}

fn host_log(
    reverse: &ReverseState,
    params: &serde_json::Map<String, Value>,
    call: &ActiveCall,
) -> Result<Value, ReverseError> {
    let level = params
        .get("level")
        .and_then(Value::as_str)
        .filter(|level| matches!(*level, "info" | "warn" | "error"))
        .ok_or_else(|| {
            ReverseError::new(-32602, "invalid_input", "level must be info, warn or error")
        })?;
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| ReverseError::new(-32602, "invalid_input", "message must be a string"))?;
    if !call.live.load(Ordering::Acquire) || now_ms() >= call.deadline_ms {
        return Err(ReverseError::new(
            -32000,
            "call_expired",
            "plugin call has expired",
        ));
    }
    {
        let now = now_ms();
        let mut window = std_lock(&reverse.log_window);
        while window
            .front()
            .is_some_and(|at| now.saturating_sub(*at) >= PLUGIN_LOG_WINDOW_MS)
        {
            window.pop_front();
        }
        if window.len() >= PLUGIN_LOG_WINDOW_MAX {
            return Err(ReverseError {
                retryable: true,
                ..ReverseError::new(-32000, "rate_limited", "plugin log rate limit exceeded")
            });
        }
        window.push_back(now);
    }
    let code = plugin_log_code(message);
    let id = &reverse.plugin.manifest.id;
    let method = &call.method;
    // Host logs and plugin diagnostics only ever carry host-controlled metadata
    // (plugin id, handler method, level, whitelisted code), never caller text.
    match level {
        "info" => {
            tracing::info!(target: "codex_mixin::plugin_log", plugin_id = %id, method = %method, code, "plugin log")
        }
        "warn" => {
            tracing::warn!(target: "codex_mixin::plugin_log", plugin_id = %id, method = %method, code, "plugin log")
        }
        _ => {
            tracing::error!(target: "codex_mixin::plugin_log", plugin_id = %id, method = %method, code, "plugin log")
        }
    }
    super::store::record_plugin_log(&reverse.root, id, level, code, method).map_err(|_| {
        ReverseError {
            retryable: true,
            ..ReverseError::new(-32000, "unavailable", "plugin diagnostics unavailable")
        }
    })?;
    Ok(Value::Null)
}

fn host_credentials_status(
    reverse: &ReverseState,
    params: &serde_json::Map<String, Value>,
    scope: &str,
) -> Result<Value, ReverseError> {
    let slot = params
        .get("slot")
        .and_then(Value::as_str)
        .filter(|slot| !slot.is_empty() && slot.len() <= MAX_CREDENTIAL_SLOT_BYTES)
        .ok_or_else(|| {
            ReverseError::new(-32602, "invalid_input", "slot must be a non-empty string")
        })?;
    let denied = || {
        ReverseError::new(
            -32000,
            "permission_denied",
            "credential slot is not granted to this handler",
        )
    };
    let unavailable = || ReverseError {
        retryable: true,
        ..ReverseError::new(-32000, "unavailable", "credential status unavailable")
    };
    let key = reverse.plugin.credential_key(slot).map_err(|_| denied())?;
    let granted = reverse
        .plugin
        .credential_keys(
            if let Some((method @ ("auth.checkin" | "auth.calls" | "auth.action"), selected)) =
                scope.split_once('/')
            {
                if selected != key {
                    return Err(denied());
                }
                method
            } else {
                scope
            },
        )
        .map_err(|_| denied())?;
    if !granted.contains(&key) {
        return Err(denied());
    }
    let secrets = load_plugin_secrets(&reverse.root, &reverse.plugin.manifest.id)
        .map_err(|_| unavailable())?;
    if !secrets.get(&key).is_some_and(|value| !value.is_empty()) {
        return Ok(json!({"configured":false}));
    }
    let snapshot =
        super::store::credential_snapshot(&reverse.root, &reverse.plugin.manifest.id, &key)
            .map_err(|_| unavailable())?;
    let mut result = json!({"configured":true});
    if let Some(expires_at_ms) = snapshot.expires_at_ms {
        result["expires_at_ms"] = json!(expires_at_ms);
    }
    Ok(result)
}

fn auth_unavailable() -> ReverseError {
    ReverseError {
        retryable: true,
        ..ReverseError::new(-32000, "unavailable", "credential store is unavailable")
    }
}

fn auth_conflict(message: &'static str) -> ReverseError {
    ReverseError {
        retryable: true,
        ..ReverseError::new(-32000, "conflict", message)
    }
}

fn auth_call_expired() -> ReverseError {
    ReverseError::new(-32000, "call_expired", "plugin call has expired")
}

fn auth_invalid(message: &'static str) -> ReverseError {
    ReverseError::new(-32602, "invalid_input", message)
}

fn auth_params(
    params: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<(), ReverseError> {
    if let Some(extra) = params.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(ReverseError::new(
            -32602,
            "invalid_input",
            format!("unexpected auth parameter: {extra}"),
        ));
    }
    Ok(())
}

fn auth_lease_id(params: &serde_json::Map<String, Value>) -> Result<&str, ReverseError> {
    params
        .get("lease_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= MAX_AUTH_LEASE_ID_BYTES)
        .ok_or_else(|| auth_invalid("lease_id must be a non-empty string"))
}

fn confirmed_action(plugin: &LoadedPlugin, action_id: &str) -> bool {
    plugin
        .manifest
        .ui
        .actions
        .iter()
        .any(|action| action.id == action_id && action.dangerous)
}

/// Only the unique session/slot the host resolved for this exact call may be
/// transacted. The plugin never names a key, provider or slot. Action calls must
/// target a declared dangerous action, which API 1.1 already required to be
/// explicitly confirmed before the host dispatched `action.run`.
fn auth_call_key(reverse: &ReverseState, call: &ActiveCall) -> Result<String, ReverseError> {
    let denied = |message: &'static str| ReverseError::new(-32000, "permission_denied", message);
    match call.scope.as_str() {
        "provider.list_models" | "provider.fetch_quota" => {}
        scope => {
            let action_id = scope
                .strip_prefix("action.run/")
                .ok_or_else(|| denied("auth transactions are not available to this call"))?;
            if !confirmed_action(&reverse.plugin, action_id) {
                return Err(denied(
                    "auth transactions require a confirmed dangerous action",
                ));
            }
        }
    }
    let purpose = reverse
        .plugin
        .manifest
        .capabilities
        .provider
        .as_ref()
        .and_then(|provider| provider.credential_purpose.as_deref())
        .ok_or_else(|| denied("plugin has no provider credential purpose"))?;
    let key = reverse
        .plugin
        .credential_key(purpose)
        .map_err(|_| denied("credential slot is unavailable"))?;
    let keys = reverse
        .plugin
        .credential_keys(&call.scope)
        .map_err(|_| denied("credential grant is unavailable"))?;
    if keys.len() != 1 || !keys.contains(&key) || call.auth_key.as_deref() != Some(key.as_str()) {
        return Err(denied("call has no unique authorized auth session"));
    }
    Ok(key)
}

fn ensure_auth_call_live(call: &ActiveCall) -> Result<(), ReverseError> {
    if !call.live.load(Ordering::Acquire) || now_ms() >= call.deadline_ms {
        return Err(auth_call_expired());
    }
    Ok(())
}

fn auth_store_error(error: anyhow::Error) -> ReverseError {
    let text = error.to_string();
    let code = text.split(':').next().map(str::trim).unwrap_or_default();
    match code {
        "conflict" => auth_conflict("credential changed during transaction"),
        "permission_denied" | "stale_activation" => {
            permission_denied("credential write is not permitted")
        }
        "invalid_input" => auth_invalid("invalid credential value"),
        "expired credential transaction" => auth_call_expired(),
        _ => auth_unavailable(),
    }
}

fn host_auth_lock(
    reverse: &ReverseState,
    params: &serde_json::Map<String, Value>,
    call: &ActiveCall,
    call_id: &str,
) -> Result<Value, ReverseError> {
    auth_params(params, &["call_id"])?;
    let key = auth_call_key(reverse, call)?;
    ensure_auth_call_live(call)?;
    let root = &reverse.root;
    let id = &reverse.plugin.manifest.id;
    let Some(file) = try_lock_auth_transaction(root, id, &key).map_err(|_| auth_unavailable())?
    else {
        return Err(auth_conflict("auth transaction is already locked"));
    };
    if reverse.plugin.check_current(root).is_err() {
        drop(file);
        std_lock(&reverse.auth_leases).clear();
        return Err(permission_denied("plugin activation is stale"));
    }
    let snapshot = credential_snapshot(root, id, &key).map_err(|_| auth_unavailable())?;
    let secrets = load_plugin_secrets(root, id).map_err(|_| auth_unavailable())?;
    let stored = match secrets.get(&key).filter(|value| !value.is_empty()) {
        Some(raw) => serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.clone())),
        None => Value::Null,
    };
    let lease_id = uuid::Uuid::new_v4().to_string();
    {
        // end_call flips `live` before draining leases, so re-checking under this
        // map lock cannot leave a lease behind for an already-ended call.
        let mut leases = std_lock(&reverse.auth_leases);
        if let Err(error) = ensure_auth_call_live(call) {
            drop(file);
            return Err(error);
        }
        leases.insert(
            lease_id.clone(),
            AuthLeaseSlot::Held(AuthLease {
                call_id: call_id.to_owned(),
                key,
                snapshot,
                _file: file,
            }),
        );
    }
    Ok(json!({"lease_id": lease_id, "stored": stored}))
}

/// Takes the caller's lease out of the shared map while its store write runs,
/// leaving a placeholder so concurrent operations on the same lease conflict.
fn take_auth_lease(
    reverse: &ReverseState,
    lease_id: &str,
    call_id: &str,
    key: &str,
) -> Result<AuthLease, ReverseError> {
    let mut leases = std_lock(&reverse.auth_leases);
    match leases.get(lease_id) {
        Some(AuthLeaseSlot::Held(lease)) => {
            if lease.call_id != call_id || lease.key != key {
                return Err(permission_denied("auth lease belongs to another call"));
            }
        }
        Some(AuthLeaseSlot::Writing {
            call_id: owner,
            key: owner_key,
        }) => {
            if owner == call_id && owner_key == key {
                return Err(auth_conflict("auth transaction is already in progress"));
            }
            return Err(permission_denied("auth lease belongs to another call"));
        }
        None => {
            return Err(ReverseError::new(
                -32000,
                "call_expired",
                "auth lease is not active",
            ));
        }
    }
    let placeholder = AuthLeaseSlot::Writing {
        call_id: call_id.to_owned(),
        key: key.to_owned(),
    };
    match leases.insert(lease_id.to_owned(), placeholder) {
        Some(AuthLeaseSlot::Held(lease)) => Ok(lease),
        Some(AuthLeaseSlot::Writing { .. }) | None => {
            Err(auth_conflict("auth transaction is already in progress"))
        }
    }
}

/// Returns a checked-out lease to the map only while the call is still live and
/// the placeholder is still present. Otherwise the lease is dropped, releasing its
/// OS lock behind any cancellation, revocation or successful `host.auth.unlock`.
fn return_auth_lease(
    reverse: &ReverseState,
    call: &ActiveCall,
    call_id: &str,
    lease_id: &str,
    mut lease: AuthLease,
    outcome: Result<CredentialSnapshot, ReverseError>,
) -> Result<Value, ReverseError> {
    if let Ok(next) = &outcome {
        lease.snapshot = next.clone();
    }
    let mut leases = std_lock(&reverse.auth_leases);
    let placeholder_current = matches!(
        leases.get(lease_id),
        Some(AuthLeaseSlot::Writing { call_id: owner, key })
            if owner == call_id && key == &lease.key
    );
    if placeholder_current && ensure_auth_call_live(call).is_ok() {
        leases.insert(lease_id.to_owned(), AuthLeaseSlot::Held(lease));
    } else {
        leases.remove(lease_id);
        drop(leases);
        drop(lease);
    }
    outcome.map(|_| json!({"data": true}))
}

fn host_auth_set(
    reverse: &ReverseState,
    params: &serde_json::Map<String, Value>,
    call: &ActiveCall,
    call_id: &str,
) -> Result<Value, ReverseError> {
    auth_params(params, &["call_id", "lease_id", "body"])?;
    let key = auth_call_key(reverse, call)?;
    let lease_id = auth_lease_id(params)?;
    let body = params
        .get("body")
        .and_then(Value::as_object)
        .ok_or_else(|| auth_invalid("body must be a JSON object"))?;
    let value =
        serde_json::to_string(body).map_err(|_| auth_invalid("body is not serializable"))?;
    if value.len() > MAX_AUTH_SESSION_BYTES {
        return Err(auth_invalid("session exceeds the size limit"));
    }
    let lease = take_auth_lease(reverse, lease_id, call_id, &key)?;
    let outcome = match ensure_auth_call_live(call) {
        Ok(()) => replace_credential(
            &reverse.root,
            &reverse.plugin,
            &key,
            &call.scope,
            &lease.snapshot,
            value,
            CredentialCommit {
                active: || call.live.load(Ordering::Acquire) && now_ms() < call.deadline_ms,
                gate: &call.commit_gate,
            },
        )
        .map_err(auth_store_error),
        Err(error) => Err(error),
    };
    return_auth_lease(reverse, call, call_id, lease_id, lease, outcome)
}

fn host_auth_remove(
    reverse: &ReverseState,
    params: &serde_json::Map<String, Value>,
    call: &ActiveCall,
    call_id: &str,
) -> Result<Value, ReverseError> {
    auth_params(params, &["call_id", "lease_id"])?;
    let key = auth_call_key(reverse, call)?;
    let confirmed = call
        .scope
        .strip_prefix("action.run/")
        .is_some_and(|action_id| confirmed_action(&reverse.plugin, action_id));
    if !confirmed {
        return Err(permission_denied(
            "credential removal requires a confirmed dangerous action",
        ));
    }
    let lease_id = auth_lease_id(params)?;
    let lease = take_auth_lease(reverse, lease_id, call_id, &key)?;
    let outcome = match ensure_auth_call_live(call) {
        Ok(()) => remove_credential(
            &reverse.root,
            &reverse.plugin,
            &key,
            &call.scope,
            &lease.snapshot,
            CredentialCommit {
                active: || call.live.load(Ordering::Acquire) && now_ms() < call.deadline_ms,
                gate: &call.commit_gate,
            },
        )
        .map_err(auth_store_error),
        Err(error) => Err(error),
    };
    return_auth_lease(reverse, call, call_id, lease_id, lease, outcome)
}

fn host_auth_unlock(
    reverse: &ReverseState,
    params: &serde_json::Map<String, Value>,
    call: &ActiveCall,
    call_id: &str,
) -> Result<Value, ReverseError> {
    auth_params(params, &["call_id", "lease_id"])?;
    let lease_id = auth_lease_id(params)?;
    let Some(key) = call.auth_key.as_deref() else {
        return Err(permission_denied("call has no authorized auth session"));
    };
    let removed = {
        let mut leases = std_lock(&reverse.auth_leases);
        match leases.get(lease_id) {
            Some(AuthLeaseSlot::Held(lease)) if lease.call_id == call_id && lease.key == key => {
                leases.remove(lease_id)
            }
            Some(AuthLeaseSlot::Writing {
                call_id: owner,
                key: owner_key,
            }) if owner == call_id && owner_key == key => {
                return Err(auth_conflict("auth transaction is already in progress"));
            }
            Some(_) => return Err(permission_denied("auth lease belongs to another call")),
            None => None,
        }
    };
    if removed.is_none() {
        return Err(ReverseError::new(
            -32000,
            "call_expired",
            "auth lease is not active",
        ));
    }
    drop(removed);
    Ok(Value::Null)
}

/// Period names accepted by `host.read('usage:summary')` and their UTC day counts.
const USAGE_SUMMARY_PERIODS: [(&str, u64); 3] = [("today", 1), ("7d", 7), ("30d", 30)];

fn host_read(
    params: &serde_json::Map<String, Value>,
    call: &ActiveCall,
) -> Result<Value, ReverseError> {
    if call.method != "ui.render" {
        return Err(ReverseError::new(
            -32000,
            "permission_denied",
            "host.read is only available to ui.render",
        ));
    }
    if !call.live.load(Ordering::Acquire) || now_ms() >= call.deadline_ms {
        return Err(ReverseError::new(
            -32000,
            "call_expired",
            "plugin call has expired",
        ));
    }
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| ReverseError::new(-32602, "invalid_input", "name must be a string"))?;
    if name != "usage:summary" {
        return Err(ReverseError::new(
            -32602,
            "invalid_input",
            "unsupported host.read name",
        ));
    }
    let query = params
        .get("params")
        .and_then(Value::as_object)
        .ok_or_else(|| ReverseError::new(-32602, "invalid_input", "params must be an object"))?;
    if query.keys().any(|key| key != "period") {
        return Err(ReverseError::new(
            -32602,
            "invalid_input",
            "unknown usage:summary parameter",
        ));
    }
    let (period, days) = query
        .get("period")
        .and_then(Value::as_str)
        .and_then(|period| {
            USAGE_SUMMARY_PERIODS
                .iter()
                .copied()
                .find(|(name, _)| *name == period)
        })
        .ok_or_else(|| {
            ReverseError::new(-32602, "invalid_input", "period must be today, 7d or 30d")
        })?;
    let state_dir = crate::config::stored_config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let summary =
        crate::usage::daily_usage_summary(&state_dir, days).map_err(|_| ReverseError {
            retryable: true,
            ..ReverseError::new(-32000, "unavailable", "usage summary unavailable")
        })?;
    let models: Vec<Value> = summary
        .models
        .iter()
        .map(|row| {
            json!({
                "model": row.model,
                "calls": row.calls,
                "errors": row.errors,
                "input": row.input,
                "output": row.output,
                "cacheRead": row.cache_read,
                "cost": row.cost,
                "unpricedRequests": row.unpriced_requests
            })
        })
        .collect();
    Ok(json!({
        "period": period,
        "since": summary.since_ms,
        "calls": summary.calls,
        "errors": summary.errors,
        "input": summary.input,
        "output": summary.output,
        "cacheRead": summary.cache_read,
        "cost": summary.cost,
        "unpricedRequests": summary.unpriced_requests,
        "totalModels": summary.total_models,
        "truncated": summary.truncated,
        "models": models
    }))
}

async fn read_bounded_line(
    reader: &mut BufReader<tokio::process::ChildStdout>,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |pos| pos + 1);
        if total + take > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "native plugin stdout frame exceeded limit",
            ));
        }
        out.extend_from_slice(&available[..take]);
        reader.consume(take);
        total += take;
        if newline.is_some() {
            return Ok(total);
        }
    }
}

fn parse_rpc_outcome(message: Value) -> Result<Value, String> {
    if let Some(error) = message.get("error") {
        let msg = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("native plugin RPC failed");
        return Err(msg.to_owned());
    }
    Ok(message.get("result").cloned().unwrap_or(Value::Null))
}

/// A formal-gateway reporting activation bound to one live sidecar connection.
/// Holding the lease keeps the idle reaper from reclaiming the child while the
/// activation remains valid; dropping it revokes the activation first.
pub(crate) struct ReportActivation {
    plugin: LoadedPlugin,
    activation_id: String,
    lease: SidecarLease,
    detached: bool,
}

impl Drop for ReportActivation {
    fn drop(&mut self) {
        if self.detached {
            return;
        }
        let handle = self.lease.handle();
        let owned = handle.revoke_activation(&self.activation_id);
        if owned || handle.activation_is_absent_or(&self.activation_id) {
            handle.terminate_now();
        }
    }
}

impl ReportActivation {
    pub(crate) async fn is_alive(&self) -> bool {
        self.lease.handle().is_alive().await
    }
}

fn validate_reporting_plugin(plugin: &LoadedPlugin) -> anyhow::Result<()> {
    ensure!(plugin.record.enabled, "plugin is disabled");
    let activation = plugin.activation()?;
    ensure!(
        plugin.manifest.schema_version == 2
            && plugin.manifest.runtime.kind == PluginRuntimeKind::NodeStdio
            && activation.api.minor >= 1,
        "plugin does not support API 1.1 activation reporting"
    );
    let provider = plugin
        .manifest
        .capabilities
        .provider
        .as_ref()
        .context("plugin has no provider capability")?;
    ensure!(
        !provider.provider_id.trim().is_empty(),
        "plugin provider id is missing"
    );
    ensure!(
        crate::plugin::negotiation::REPORT_CAPABILITIES
            .iter()
            .any(|capability| activation.accepted.contains(*capability)),
        "plugin accepted no reporting capability"
    );
    Ok(())
}

fn report_settings(plugin: &LoadedPlugin) -> BTreeMap<String, Value> {
    let mut settings = effective_settings(&plugin.manifest, &plugin.record.settings);
    settings.retain(|key, _| {
        plugin
            .manifest
            .settings_schema
            .iter()
            .any(|field| &field.key == key && field.kind != crate::plugin::SettingFieldKind::Secret)
    });
    settings
}

async fn attach_activation(
    handle: &SidecarHandle,
    plugin: &LoadedPlugin,
    activation_id: &str,
) -> anyhow::Result<()> {
    let Some(reverse) = &handle.reverse else {
        anyhow::bail!("plugin has no API 1.1 reverse channel");
    };
    plugin.check_current(&reverse.root)?;
    validate_reporting_plugin(plugin)?;
    let (active_account, accounts) = if plugin.allows("host.reports.accounts@1") {
        let (root, plugin) = (reverse.root.clone(), plugin.clone());
        tokio::task::spawn_blocking(move || super::store::account_report_scope(&root, &plugin))
            .await??
    } else {
        (None, Vec::new())
    };
    let activation = plugin.activation()?;
    let provider = plugin
        .manifest
        .capabilities
        .provider
        .as_ref()
        .context("plugin has no provider capability")?;
    *std_lock(&reverse.activation) = Some(ActivationBinding {
        id: activation_id.to_owned(),
        provider_id: provider.provider_id.clone(),
        install_revision: activation.install_revision.clone(),
        grant_revision: activation.grant_revision.clone(),
        accounts: accounts.clone(),
    });
    let mut params = json!({
        "activation_id": activation_id,
        "provider_id": provider.provider_id,
        "settings": report_settings(plugin),
        "load_ttl_ms": REPORT_LOAD_TTL_MS,
    });
    if plugin.allows("host.reports.accounts@1") {
        params["account_ref"] = json!(active_account);
        params["accounts"] = json!(accounts);
    }
    if let Err(error) = handle.send_activation_notification(&params).await {
        handle.revoke_activation(activation_id);
        return Err(error);
    }
    Ok(())
}

#[derive(Default)]
pub struct SidecarPool {
    // The same plugin id may be active in multiple independent gateway
    // configurations. Replacing one installation must not kill another.
    handles: Arc<Mutex<HashMap<PathBuf, Arc<SidecarHandle>>>>,
    reaper_running: Arc<AtomicBool>,
}

impl SidecarPool {
    pub(crate) async fn install_vendor_cli(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        timeout: Duration,
        progress: tokio::sync::watch::Sender<CliProgress>,
    ) -> anyhow::Result<Value> {
        const METHOD: &str = "auth.cli_install";
        plugin.check_current(root)?;
        negotiated::authorize(plugin, METHOD)?;
        let lease = self.acquire(root, plugin).await?;
        let params = negotiated::envelope(root, plugin, METHOD, json!({}))?;
        let id = params["call_id"]
            .as_str()
            .context("missing call_id")?
            .to_owned();
        let reply = lease
            .handle()
            .call(
                METHOD,
                params,
                timeout,
                Some(CallBinding {
                    id: &id,
                    scope: METHOD,
                    cli_progress: Some(progress),
                }),
            )
            .await?;
        plugin.check_current(root)?;
        Ok(reply)
    }
    pub(crate) async fn pin_for_auth(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
    ) -> anyhow::Result<SidecarLease> {
        plugin.check_current(root)?;
        self.acquire(root, plugin).await
    }
    fn ensure_idle_reaper(&self) {
        if self
            .reaper_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let handles = Arc::clone(&self.handles);
        let running = Arc::clone(&self.reaper_running);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(IDLE_REAP_INTERVAL);
            interval.tick().await;
            loop {
                interval.tick().await;
                let mut expired = Vec::new();
                let should_stop = {
                    let mut map = handles.lock().await;
                    let idle: Vec<_> = map
                        .iter()
                        .filter(|(_, handle)| handle.is_idle_expired())
                        .map(|(plugin_id, _)| plugin_id.clone())
                        .collect();
                    for plugin_id in idle {
                        if let Some(handle) = map.remove(&plugin_id) {
                            expired.push(handle);
                        }
                    }
                    map.is_empty()
                };
                for handle in expired {
                    handle.shutdown().await;
                }
                if should_stop {
                    let map = handles.lock().await;
                    if map.is_empty() {
                        running.store(false, Ordering::Release);
                        break;
                    }
                }
            }
        });
    }
    pub async fn call_plugin(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        method: &str,
        payload: Value,
    ) -> anyhow::Result<Value> {
        self.call_plugin_with_timeout(root, plugin, method, payload, DEFAULT_RPC_TIMEOUT)
            .await
    }

    pub async fn call_plugin_with_timeout(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        method: &str,
        payload: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        let _ledger = observer_ledger::guard(root, plugin, method).await?;
        if plugin.manifest.schema_version == 2 {
            return self
                .call_v2_with_refresh(root, plugin, method, payload, timeout)
                .await;
        }
        ensure!(
            method != "provider.prepare_request" || payload["account_ref"].is_null(),
            "legacy plugin has no account seats"
        );
        let lease = self.acquire(root, plugin).await?;
        let handle = lease.handle();
        let settings = effective_settings(&plugin.manifest, &plugin.record.settings);
        let mut secrets =
            if plugin.manifest.permissions.secrets == crate::plugin::SecretAccess::OwnNamespace {
                load_plugin_secrets(root, &plugin.manifest.id)?
            } else {
                BTreeMap::new()
            };
        if plugin.manifest.id == "workbuddy-proxy"
            && plugin
                .manifest
                .ui
                .actions
                .iter()
                .any(|action| action.id == "browser_login")
            && !method.starts_with("auth.")
        {
            let key = if settings.get("region").and_then(Value::as_str) == Some("intl") {
                "browser_session_intl"
            } else {
                "browser_session_cn"
            };
            if due_workbuddy_session(&secrets, key).is_some()
                && !(matches!(method, "provider.prepare_request" | "provider.list_models")
                    && secrets
                        .get("api_key")
                        .is_some_and(|key| !key.trim().is_empty()))
            {
                secrets = refresh_workbuddy_session(root, handle, &settings, key).await?;
            }
        }
        let params = json!({
            "plugin_id": plugin.manifest.id,
            "settings": settings,
            "secrets": secrets,
            "payload": payload,
        });
        handle.call(method, params, timeout, None).await
    }

    async fn call_v2_with_refresh(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        method: &str,
        mut payload: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        plugin.check_current(root)?;
        negotiated::authorize(plugin, method)?;
        if method == "provider.prepare_request"
            && plugin.allows("provider.account_pool@1")
            && payload["account_ref"].is_null()
            && plugin.credential_keys(method)?.len() == 1
        {
            let (work_root, work_plugin) = (root.to_path_buf(), plugin.clone());
            let seats = tokio::task::spawn_blocking(move || {
                super::store::provider_account_seats(
                    &work_root,
                    &work_plugin,
                    "provider.prepare_request",
                )
            })
            .await??;
            if let Some(selected) = seats.iter().find(|seat| seat["selected"] == true) {
                payload["account_ref"] = selected["account_ref"].clone();
            }
        }
        if let Some(account) = payload["account_ref"].as_str()
            && method == "provider.prepare_request"
        {
            let account = account.to_owned();
            return self
                .prepare_for_seat(root, plugin, &account, payload, timeout)
                .await;
        }
        let purpose = plugin
            .manifest
            .capabilities
            .provider
            .as_ref()
            .and_then(|p| p.credential_purpose.as_deref())
            .filter(|_| plugin.allows("auth.refresh@1"));
        if let Some(purpose) = purpose
            && matches!(method, "search.query" | "search.read")
        {
            return tokio::time::timeout(
                timeout,
                self.search_with_scoped_refresh(root, plugin, method, purpose, payload, timeout),
            )
            .await
            .context("plugin search or credential refresh timed out")?;
        }
        let purpose = purpose.filter(|_| method == "provider.prepare_request");
        let Some(purpose) = purpose else {
            return self
                .negotiated_call(root, plugin, method, payload, timeout)
                .await;
        };
        if plugin.allows("provider.selected_credential@1") {
            return self
                .prepare_with_selected_credential(root, plugin, purpose, payload, timeout)
                .await;
        }
        let key = plugin.credential_key(purpose)?;
        let s = super::store::credential_snapshot(root, &plugin.manifest.id, &key)?;
        let rejected = payload["force_refresh"].as_bool().unwrap_or(false);
        let expiring = s
            .expires_at_ms
            .is_some_and(|e| e <= now_ms().saturating_add(60_000));
        // A manually configured API key has no refresh token; leave it on the normal retry path.
        if (rejected || expiring)
            && load_plugin_secrets(root, &plugin.manifest.id)?.contains_key(&key)
        {
            self.refresh_credential(
                root,
                plugin,
                purpose,
                if rejected {
                    "auth_rejected"
                } else {
                    "expiring"
                },
            )
            .await?;
            return self
                .negotiated_call(root, plugin, method, payload, timeout)
                .await;
        }
        let result = self
            .negotiated_call(root, plugin, method, payload.clone(), timeout)
            .await;
        if result
            .as_ref()
            .err()
            .and_then(|err| err.downcast_ref::<crate::plugin::negotiation::RpcFault>())
            .is_some_and(|f| f.code == "credential_expired")
        {
            self.refresh_credential(root, plugin, purpose, "expiring")
                .await?;
            return self
                .negotiated_call(root, plugin, method, payload, timeout)
                .await;
        }
        result
    }

    async fn prepare_for_seat(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        account: &str,
        payload: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        const PREPARE: &str = "provider.prepare_request";
        let mut observed = load_seat(root, plugin, PREPARE, account).await?;
        let refresh = plugin.allows("auth.refresh@1")
            && plugin
                .credential_keys("auth.refresh")?
                .contains(&observed.key);
        let force = payload["force_refresh"] == true;
        let now = now_ms();
        ensure!(
            refresh || observed.snapshot.expires_at_ms.is_none_or(|at| at > now),
            "account seat credential is expired"
        );
        let expiring = observed
            .snapshot
            .expires_at_ms
            .is_some_and(|at| at <= now.saturating_add(60_000));
        if refresh && (force || expiring) {
            self.refresh_seat(
                root,
                plugin,
                account,
                &observed,
                if force { "auth_rejected" } else { "expiring" },
            )
            .await?;
            observed = load_seat(root, plugin, PREPARE, account).await?;
        }
        let mut result = self
            .negotiated_call(root, plugin, PREPARE, payload.clone(), timeout)
            .await;
        let credential_expired = result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<crate::plugin::negotiation::RpcFault>())
            .is_some_and(|error| error.code == "credential_expired");
        if refresh && !force && !expiring && credential_expired {
            self.refresh_seat(root, plugin, account, &observed, "expiring")
                .await?;
            result = self
                .negotiated_call(root, plugin, PREPARE, payload, timeout)
                .await;
        }
        let mut result = result?;
        load_seat(root, plugin, PREPARE, account).await?;
        result
            .as_object_mut()
            .context("invalid provider preparation")?
            .insert("account_ref".to_owned(), json!(account));
        Ok(result)
    }

    async fn refresh_seat(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        account: &str,
        observed: &super::store::SeatCredential,
        reason: &str,
    ) -> anyhow::Result<()> {
        const REFRESH: &str = "auth.refresh";
        plugin.activation()?.permits("auth.refresh@1")?;
        // Serialize rotations with the default slot path. Resolve the epoch
        // again under the lease so a concurrent profile move stays safe.
        let path = root
            .join("auth-transactions")
            .join(format!("{}.{}", plugin.manifest.id, observed.key));
        let _lease = tokio::task::spawn_blocking(move || crate::platform::oauth::lock_oauth(&path))
            .await??;
        let current = load_seat(root, plugin, REFRESH, account).await?;
        if current.value != observed.value {
            return Ok(());
        }
        let deadline = now_ms().saturating_add(DEFAULT_RPC_TIMEOUT.as_millis() as u64);
        let response = self.negotiated_call(root, plugin, REFRESH, json!({
            "purpose":current.key,"reason":reason,"credential_revision":current.snapshot.revision,
            "account_ref":account,
        }), DEFAULT_RPC_TIMEOUT).await?;
        let (root, plugin, account) = (root.to_path_buf(), plugin.clone(), account.to_owned());
        tokio::task::spawn_blocking(move || {
            super::store::commit_seat_refresh(
                &root, &plugin, &account, &current, &response, deadline,
            )
        })
        .await?
    }

    async fn search_with_scoped_refresh(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        method: &str,
        purpose: &str,
        payload: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        let granted = plugin.credential_keys(method)?;
        let key = plugin.credential_key(purpose).ok();
        let Some(key) = key.filter(|key| granted.len() == 1 && granted.contains(key)) else {
            return self
                .negotiated_call(root, plugin, method, payload, timeout)
                .await;
        };
        if !plugin.credential_keys("auth.refresh")?.contains(&key) {
            return self
                .negotiated_call(root, plugin, method, payload, timeout)
                .await;
        }
        let observed = super::store::credential_snapshot(root, &plugin.manifest.id, &key)?;
        if !load_plugin_secrets(root, &plugin.manifest.id)?.contains_key(&key) {
            return self
                .negotiated_call(root, plugin, method, payload, timeout)
                .await;
        }
        if observed
            .expires_at_ms
            .is_some_and(|at| at <= now_ms().saturating_add(60_000))
        {
            self.refresh_credential_at(root, plugin, purpose, "expiring", Some(observed))
                .await?;
            return self
                .negotiated_call(root, plugin, method, payload, timeout)
                .await;
        }
        let result = self
            .negotiated_call(root, plugin, method, payload.clone(), timeout)
            .await;
        if result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<crate::plugin::negotiation::RpcFault>())
            .is_some_and(|fault| fault.code == "credential_expired")
        {
            self.refresh_credential_at(root, plugin, purpose, "expiring", Some(observed))
                .await?;
            return self
                .negotiated_call(root, plugin, method, payload, timeout)
                .await;
        }
        result
    }
    /// Only the provider knows which credential signed this particular request. A
    /// static-key request stays independent of an unrelated, possibly expired session.
    async fn prepare_with_selected_credential(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        purpose: &str,
        payload: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        const METHOD: &str = "provider.prepare_request";
        let key = plugin.credential_key(purpose)?;
        let snapshot = plugin
            .credential_keys(METHOD)?
            .contains(&key)
            .then(|| super::store::credential_snapshot(root, &plugin.manifest.id, &key))
            .transpose()?;
        let response = self
            .negotiated_call(root, plugin, METHOD, payload.clone(), timeout)
            .await;
        let expired = match &response {
            Ok(result) if result["uses_refresh_credential"] != true => return response,
            Ok(_) => snapshot
                .as_ref()
                .and_then(|s| s.expires_at_ms)
                .is_some_and(|t| t <= now_ms().saturating_add(60_000)),
            Err(e)
                if e.downcast_ref::<crate::plugin::negotiation::RpcFault>()
                    .is_some_and(|f| f.code == "credential_expired") =>
            {
                true
            }
            Err(_) => return response,
        };
        let reason = if payload["force_refresh"] == true {
            "auth_rejected"
        } else if expired {
            "expiring"
        } else {
            return response;
        };
        let observed = snapshot.context(
            "permission_denied: refresh credential is not granted to request preparation",
        )?;
        ensure!(
            load_plugin_secrets(root, &plugin.manifest.id)?.contains_key(&key),
            "missing selected refresh credential"
        );
        self.refresh_credential_at(root, plugin, purpose, reason, Some(observed))
            .await?;
        // Reprepare once, even if another host rotated the credential while this call was in flight.
        self.negotiated_call(root, plugin, METHOD, payload, timeout)
            .await
    }
    async fn negotiated_call(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        method: &str,
        payload: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        // Authorize before starting a process, reading credentials or emitting an RPC.
        plugin.check_current(root)?;
        negotiated::authorize(plugin, method)?;
        let lease = self.acquire(root, plugin).await?;
        let scope = negotiated::scope(method, &payload)?;
        let (params, default_seat) = if scope.ends_with("/seat")
            || (method == "provider.prepare_request" && plugin.allows("provider.account_pool@1"))
        {
            let (work_root, work_plugin, work_method) =
                (root.to_path_buf(), plugin.clone(), method.to_owned());
            tokio::task::spawn_blocking(move || {
                let seat = if work_method == "provider.prepare_request"
                    && payload["account_ref"].is_null()
                {
                    default_pool_session(&work_root, &work_plugin)?
                } else {
                    None
                };
                let params = negotiated::envelope(&work_root, &work_plugin, &work_method, payload)?;
                Ok::<_, anyhow::Error>((params, seat))
            })
            .await??
        } else {
            (negotiated::envelope(root, plugin, method, payload)?, None)
        };
        let call_id = params["call_id"]
            .as_str()
            .context("missing call_id")?
            .to_owned();
        let default_url = if method == "provider.prepare_request" {
            Some(
                params["input"]["default_url"]
                    .as_str()
                    .context("missing provider URL")?
                    .to_owned(),
            )
        } else {
            None
        };
        // Bind reverse calls (API 1.1 only) once the call holds its parent permit.
        let mut result = lease
            .handle()
            .call(
                method,
                params,
                timeout,
                Some(CallBinding {
                    id: &call_id,
                    scope: &scope,
                    cli_progress: None,
                }),
            )
            .await?;
        if default_url.is_some() && plugin.allows("provider.selected_credential@1") {
            let selected = result
                .get("uses_refresh_credential")
                .and_then(Value::as_bool)
                .context("invalid provider credential selection")?;
            if selected {
                let purpose = plugin
                    .manifest
                    .capabilities
                    .provider
                    .as_ref()
                    .and_then(|p| p.credential_purpose.as_deref())
                    .context("missing refresh purpose")?;
                ensure!(
                    plugin
                        .credential_keys(method)?
                        .contains(&plugin.credential_key(purpose)?),
                    "permission_denied: refresh credential is not granted to request preparation"
                );
            }
        }
        if let Some(default) = default_url {
            let target = result
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.trim().is_empty())
                .unwrap_or(&default);
            ensure!(
                plugin
                    .activation()?
                    .upstream_origins
                    .contains(&crate::plugin::negotiation::origin(target, false)?),
                "permission_denied: upstream origin not granted"
            );
        }
        plugin.check_current(root)?;
        if method == "provider.prepare_request" {
            if let Some(result) = result.as_object_mut() {
                result.remove("account_ref");
            }
            if result["uses_refresh_credential"] == true
                && let Some((slot, observed)) = default_seat
            {
                let current = super::store::credential_snapshot(root, &plugin.manifest.id, &slot)?;
                ensure!(
                    current.revision == observed.revision,
                    "account seat changed during prepare"
                );
                result["account_ref"] = json!(super::store::checkin_account_ref(
                    &plugin.manifest.id,
                    &slot,
                    &current
                ));
            }
        }
        Ok(result)
    }
    pub async fn refresh_credential(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        purpose: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        self.refresh_credential_at(root, plugin, purpose, reason, None)
            .await
    }

    pub(crate) async fn refresh_checkin_credential(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        key: &str,
        account_ref: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        const REFRESH: &str = "auth.refresh";
        plugin.activation()?.permits("auth.refresh@1")?;
        ensure!(
            plugin.credential_keys(REFRESH)?.contains(key),
            "permission_denied: check-in refresh"
        );
        let path = root
            .join("auth-transactions")
            .join(format!("{}.{key}", plugin.manifest.id));
        let _lease = tokio::task::spawn_blocking(move || crate::platform::oauth::lock_oauth(&path))
            .await??;
        let snapshot = super::store::credential_snapshot(root, &plugin.manifest.id, key)?;
        ensure!(
            account_ref == super::store::checkin_account_ref(&plugin.manifest.id, key, &snapshot),
            "check-in account changed before refresh"
        );
        let deadline = now_ms().saturating_add(DEFAULT_RPC_TIMEOUT.as_millis() as u64);
        let response = self
            .negotiated_call(
                root,
                plugin,
                REFRESH,
                json!({
                    "purpose":key,"reason":reason,"credential_revision":snapshot.revision,
                    "checkin_account_ref":account_ref,
                }),
                DEFAULT_RPC_TIMEOUT,
            )
            .await?;
        super::store::commit_credential(root, plugin, key, REFRESH, &snapshot, response, deadline)
    }
    async fn refresh_credential_at(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        purpose: &str,
        reason: &str,
        observed: Option<super::store::CredentialSnapshot>,
    ) -> anyhow::Result<()> {
        let a = plugin.activation()?;
        a.permits("auth.refresh@1")?;
        let key = plugin.credential_key(purpose)?;
        let purpose = key.as_str();
        ensure!(
            plugin.credential_keys("auth.refresh")?.contains(purpose),
            "permission_denied: refresh purpose"
        );
        let snapshot = match observed {
            Some(s) => s,
            None => super::store::credential_snapshot(root, &plugin.manifest.id, purpose)?,
        };
        // Avoid redundant rotations across host processes. Do not hold the registry lock over RPC.
        let lock_path = root
            .join("auth-transactions")
            .join(format!("{}.{purpose}", plugin.manifest.id));
        let _lock =
            tokio::task::spawn_blocking(move || crate::platform::oauth::lock_oauth(&lock_path))
                .await??;
        plugin.check_current(root)?;
        if super::store::credential_snapshot(root, &plugin.manifest.id, purpose)?.revision
            != snapshot.revision
        {
            return Ok(());
        }
        let deadline = now_ms().saturating_add(DEFAULT_RPC_TIMEOUT.as_millis() as u64);
        let result = self
            .negotiated_call(
                root,
                plugin,
                "auth.refresh",
                json!({"purpose":purpose,"reason":reason,"credential_revision":snapshot.revision}),
                DEFAULT_RPC_TIMEOUT,
            )
            .await?;
        super::store::commit_credential(
            root,
            plugin,
            purpose,
            "auth.refresh",
            &snapshot,
            result,
            deadline,
        )
    }

    pub async fn evict(&self, plugin_id: &str) {
        // Preserve the public id-only API for callers with a private pool.
        let paths: Vec<_> = self
            .handles
            .lock()
            .await
            .keys()
            .filter(|path| path.file_name().is_some_and(|name| name == plugin_id))
            .cloned()
            .collect();
        for path in paths {
            self.evict_installation(&path).await;
        }
    }

    pub(crate) async fn evict_installation(&self, path: &Path) {
        let removed = self.handles.lock().await.remove(path);
        if let Some(handle) = removed {
            handle.shutdown().await;
        }
    }

    pub async fn evict_idle(&self) {
        let mut expired = Vec::new();
        {
            let mut map = self.handles.lock().await;
            let idle: Vec<_> = map
                .iter()
                .filter(|(_, handle)| handle.is_idle_expired())
                .map(|(plugin_id, _)| plugin_id.clone())
                .collect();
            for plugin_id in idle {
                if let Some(handle) = map.remove(&plugin_id) {
                    expired.push(handle);
                }
            }
        }
        for handle in expired {
            handle.shutdown().await;
        }
    }

    pub(crate) async fn start_reporting(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
    ) -> anyhow::Result<ReportActivation> {
        validate_reporting_plugin(plugin)?;
        let lease = self.acquire(root, plugin).await?;
        let activation_id = uuid::Uuid::new_v4().to_string();
        attach_activation(lease.handle(), plugin, &activation_id).await?;
        Ok(ReportActivation {
            plugin: plugin.clone(),
            activation_id,
            lease,
            detached: false,
        })
    }

    pub(crate) async fn stop_reporting(&self, mut activation: ReportActivation) {
        let handle = Arc::clone(&activation.lease.0);
        let path = activation.plugin.dir.clone();
        let owned = handle.revoke_activation(&activation.activation_id);
        let absent = handle.activation_is_absent_or(&activation.activation_id);
        activation.detached = true;
        drop(activation);
        if !owned && !absent {
            return;
        }
        let removed = {
            let mut map = self.handles.lock().await;
            if map
                .get(&path)
                .is_some_and(|current| Arc::ptr_eq(current, &handle))
            {
                map.remove(&path)
            } else {
                None
            }
        };
        if let Some(handle) = removed {
            handle.shutdown().await;
        }
    }

    async fn acquire(&self, root: &Path, plugin: &LoadedPlugin) -> anyhow::Result<SidecarLease> {
        let fingerprint = format!(
            "{}:{}",
            plugin.manifest.version, plugin.record.installed_at_ms
        );
        let fingerprint = if plugin.manifest.schema_version == 2 {
            let a = plugin.activation()?;
            format!("{}:{}", a.install_revision, a.grant_revision)
        } else {
            fingerprint
        };
        let mut expired = Vec::new();
        let existing = {
            let mut map = self.handles.lock().await;
            let idle: Vec<_> = map
                .iter()
                .filter(|(_, handle)| handle.is_idle_expired())
                .map(|(plugin_id, _)| plugin_id.clone())
                .collect();
            for plugin_id in idle {
                if let Some(handle) = map.remove(&plugin_id) {
                    expired.push(handle);
                }
            }
            map.get(&plugin.dir)
                .filter(|handle| handle.fingerprint == fingerprint)
                .cloned()
                .map(SidecarLease::acquire)
        };
        for handle in expired {
            handle.shutdown().await;
        }
        if let Some(lease) = existing {
            if lease.handle().is_alive().await {
                return Ok(lease);
            }
            let mut map = self.handles.lock().await;
            if map
                .get(&plugin.dir)
                .is_some_and(|old| Arc::ptr_eq(old, &lease.0))
            {
                map.remove(&plugin.dir);
            }
            drop(map);
            drop(lease);
        }
        let spawned = SidecarHandle::spawn(root, plugin, fingerprint).await?;
        if plugin.manifest.schema_version == 2 {
            let result = negotiated::handshake(&spawned, plugin, false)
                .await
                .and_then(|accepted| {
                    ensure!(
                        accepted == plugin.activation()?.accepted,
                        "handshake changed since staging"
                    );
                    plugin.check_current(root)
                });
            if let Err(error) = result {
                spawned.shutdown().await;
                return Err(error);
            }
        }
        let lease = SidecarLease::acquire(Arc::clone(&spawned));
        let replaced = {
            let mut map = self.handles.lock().await;
            if let Some(winner) = map
                .get(&plugin.dir)
                .filter(|h| h.fingerprint == spawned.fingerprint && !Arc::ptr_eq(h, &spawned))
            {
                let winner = SidecarLease::acquire(Arc::clone(winner));
                drop(map);
                spawned.shutdown().await;
                return Ok(winner);
            }
            map.insert(plugin.dir.clone(), spawned)
        };
        if let Some(previous) = replaced {
            previous.shutdown().await;
        }
        self.ensure_idle_reaper();
        Ok(lease)
    }
}

fn default_pool_session(
    root: &Path,
    plugin: &LoadedPlugin,
) -> anyhow::Result<Option<(String, CredentialSnapshot)>> {
    let Some(purpose) = plugin
        .manifest
        .capabilities
        .provider
        .as_ref()
        .and_then(|provider| provider.credential_purpose.as_deref())
    else {
        return Ok(None);
    };
    let key = plugin.credential_key(purpose)?;
    if !plugin
        .credential_keys("provider.account_pool")?
        .contains(&key)
        || !plugin
            .credential_keys("provider.prepare_request")?
            .contains(&key)
    {
        return Ok(None);
    }
    let snapshot = super::store::credential_snapshot(root, &plugin.manifest.id, &key)?;
    Ok(Some((key, snapshot)))
}

async fn load_seat(
    root: &Path,
    plugin: &LoadedPlugin,
    method: &'static str,
    account: &str,
) -> anyhow::Result<super::store::SeatCredential> {
    let (root, plugin, account) = (root.to_path_buf(), plugin.clone(), account.to_owned());
    tokio::task::spawn_blocking(move || {
        super::store::resolve_seat(&root, &plugin, method, &account)
    })
    .await?
}

fn due_workbuddy_session<'a>(secrets: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    let raw = secrets.get(key)?;
    let session: Value = serde_json::from_str(raw).ok()?;
    let expiry = session.get("expiresAt").and_then(Value::as_u64)?;
    let refresh_expiry = session
        .get("refreshExpiresAt")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let now = now_ms();
    let refreshable = session
        .get("refreshToken")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty());
    (refreshable
        && expiry > 0
        && expiry <= now + 60_000
        && (refresh_expiry == 0 || refresh_expiry > now))
        .then_some(raw.as_str())
}

async fn refresh_workbuddy_session(
    root: &Path,
    handle: &SidecarHandle,
    settings: &BTreeMap<String, Value>,
    key: &'static str,
) -> anyhow::Result<BTreeMap<String, String>> {
    const ID: &str = "workbuddy-proxy";
    // Another desktop, CLI or gateway process may have rotated this credential.
    let lock_path = root
        .join("secrets")
        .join(format!("workbuddy-refresh-{key}.json"));
    let _lock = tokio::task::spawn_blocking(move || crate::platform::oauth::lock_oauth(&lock_path))
        .await??;
    let secrets = load_plugin_secrets(root, ID)?;
    let Some(previous) = due_workbuddy_session(&secrets, key) else {
        return Ok(secrets);
    };
    let response = handle
        .call(
            "auth.refresh",
            json!({ "settings": settings, "secrets": { (key): previous } }),
            Duration::from_secs(10),
            None,
        )
        .await;
    let refreshed = match response {
        Ok(session)
            if session
                .get("accessToken")
                .and_then(Value::as_str)
                .is_some_and(|token| !token.is_empty()) =>
        {
            session
        }
        _ => {
            tracing::debug!("WorkBuddy browser session refresh failed; keeping the stored session");
            return Ok(secrets);
        }
    };
    let root = root.to_owned();
    let previous = previous.to_owned();
    tokio::task::spawn_blocking(move || {
        update_plugin_secrets(&root, ID, |secrets| {
            if secrets.get(key) != Some(&previous) {
                return false;
            }
            secrets.insert(key.to_owned(), refreshed.to_string());
            true
        })
    })
    .await?
}
