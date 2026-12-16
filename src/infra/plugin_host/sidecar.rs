//! Isolated child-process runner for Node.js native plugins using multiplexed
//! NDJSON JSON-RPC 2.0 over private stdin/stdout pipes.
//!
//! Each plugin runs in its own isolated child process with an owner-only data
//! directory, receives only its own namespace settings and secrets, and is
//! evicted automatically after a short `IDLE_TTL` so on-demand Node.js
//! sidecars do not linger in the background.

mod negotiated;
mod observer_ledger;
pub use negotiated::preflight;
pub(crate) use negotiated::preflight_with_state;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, anyhow, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, oneshot};

use crate::platform::{
    apply_safe_plugin_env, ensure_owner_only_dir, prepare_background_tokio_command,
};
use crate::plugin::PluginRuntimeKind;

use super::store::{
    LoadedPlugin, effective_settings, load_plugin_secrets, now_ms, update_plugin_secrets,
};

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// On-demand sidecars exit quickly once their work is done: the reaper runs
/// every 10s, so an idle child is reclaimed between 15s and 25s.
const IDLE_TTL_MS: u64 = 15 * 1000;
const IDLE_REAP_INTERVAL: Duration = Duration::from_secs(10);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 8 * 1024;

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// Keeps a handle out of the idle reaper from `acquire` until the caller's RPC
/// completes (or is cancelled), refreshing `last_used_ms` on drop.
struct SidecarLease(Arc<SidecarHandle>);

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

struct SidecarHandle {
    v2: bool,
    permits: tokio::sync::Semaphore,
    fingerprint: String,
    stdin: Mutex<ChildStdin>,
    pending: PendingMap,
    next_id: AtomicU64,
    last_used_ms: AtomicU64,
    in_flight: AtomicU64,
    stderr_tail: Arc<StdMutex<Vec<u8>>>,
    child: Mutex<Child>,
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
        let stdin = child.stdin.take().context("plugin child missing stdin")?;
        let stdout = child.stdout.take().context("plugin child missing stdout")?;
        let stderr = child.stderr.take().context("plugin child missing stderr")?;

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let stderr_tail = Arc::new(StdMutex::new(Vec::<u8>::new()));
        spawn_stderr_drain(stderr, Arc::clone(&stderr_tail));
        let v2 = plugin.manifest.schema_version == 2;
        spawn_stdout_router(stdout, Arc::clone(&pending), v2);

        Ok(Arc::new(Self {
            v2,
            permits: tokio::sync::Semaphore::new(negotiated::MAX_IN_FLIGHT),
            fingerprint,
            stdin: Mutex::new(stdin),
            pending,
            next_id: AtomicU64::new(1),
            last_used_ms: AtomicU64::new(now_ms()),
            in_flight: AtomicU64::new(0),
            stderr_tail,
            child: Mutex::new(child),
        }))
    }

    async fn is_alive(&self) -> bool {
        let mut child = self.child.lock().await;
        matches!(child.try_wait(), Ok(None))
    }

    fn is_idle_expired(&self) -> bool {
        self.in_flight.load(Ordering::Relaxed) == 0
            && now_ms().saturating_sub(self.last_used_ms.load(Ordering::Relaxed)) > IDLE_TTL_MS
    }

    /// Kill and reap the child explicitly so evicted sidecars never linger as
    /// zombies until the whole process exits.
    async fn shutdown(&self) {
        let mut child = self.child.lock().await;
        let _ = child.start_kill();
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, child.wait()).await;
    }

    async fn call(&self, method: &str, params: Value, timeout: Duration) -> anyhow::Result<Value> {
        let _permit = if self.v2 {
            Some(
                tokio::time::timeout(timeout, self.permits.acquire())
                    .await
                    .context("plugin call capacity timeout")??,
            )
        } else {
            None
        };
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
        self.pending.lock().await.insert(id, tx);
        {
            let mut stdin = self.stdin.lock().await;
            if let Err(error) = write_rpc_line(&mut stdin, &line).await {
                self.pending.lock().await.remove(&id);
                return Err(error.context(format!("send RPC `{method}` to native plugin")));
            }
        }
        self.last_used_ms.store(now_ms(), Ordering::Relaxed);
        match tokio::time::timeout(timeout, rx).await {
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
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(anyhow!(
                    "native plugin timed out after {}s handling `{method}`",
                    timeout.as_secs()
                ))
            }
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

async fn write_rpc_line(stdin: &mut ChildStdin, line: &str) -> anyhow::Result<()> {
    stdin.write_all(line.as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await?;
    Ok(())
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

fn spawn_stdout_router(stdout: tokio::process::ChildStdout, pending: PendingMap, v2: bool) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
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
            if v2
                && (message.get("method").is_some()
                    || message["jsonrpc"] != "2.0"
                    || message.get("result").is_some() == message.get("error").is_some())
            {
                continue;
            }
            let Some(id) = message.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let tx = pending.lock().await.remove(&id);
            if let Some(tx) = tx {
                let outcome = if v2 && let Some(error) = message.get("error") {
                    Err(negotiated::safe_error(error))
                } else {
                    parse_rpc_outcome(message)
                };
                let _ = tx.send(outcome);
            }
        }
        // Wake all remaining callers if the child stdout closed unexpectedly.
        pending.lock().await.clear();
    });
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

#[derive(Default)]
pub struct SidecarPool {
    handles: Arc<Mutex<HashMap<String, Arc<SidecarHandle>>>>,
    reaper_running: Arc<AtomicBool>,
}

impl SidecarPool {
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
                    let idle: Vec<String> = map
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
        handle.call(method, params, timeout).await
    }

    async fn call_v2_with_refresh(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        method: &str,
        payload: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        plugin.check_current(root)?;
        negotiated::authorize(plugin, method)?;
        let purpose = plugin
            .manifest
            .capabilities
            .provider
            .as_ref()
            .and_then(|p| p.credential_purpose.as_deref())
            .filter(|_| method == "provider.prepare_request" && plugin.allows("auth.refresh@1"));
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
        let params = negotiated::envelope(root, plugin, method, payload)?;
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
        let result = lease.handle().call(method, params, timeout).await?;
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
        let removed = self.handles.lock().await.remove(plugin_id);
        if let Some(handle) = removed {
            handle.shutdown().await;
        }
    }

    pub async fn evict_idle(&self) {
        let mut expired = Vec::new();
        {
            let mut map = self.handles.lock().await;
            let idle: Vec<String> = map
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
            let idle: Vec<String> = map
                .iter()
                .filter(|(_, handle)| handle.is_idle_expired())
                .map(|(plugin_id, _)| plugin_id.clone())
                .collect();
            for plugin_id in idle {
                if let Some(handle) = map.remove(&plugin_id) {
                    expired.push(handle);
                }
            }
            map.get(&plugin.manifest.id)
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
                .get(&plugin.manifest.id)
                .is_some_and(|old| Arc::ptr_eq(old, &lease.0))
            {
                map.remove(&plugin.manifest.id);
            }
            drop(map);
            drop(lease);
        }
        let spawned = SidecarHandle::spawn(root, plugin, fingerprint).await?;
        if plugin.manifest.schema_version == 2 {
            let result = negotiated::handshake(&spawned, plugin)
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
                .get(&plugin.manifest.id)
                .filter(|h| h.fingerprint == spawned.fingerprint && !Arc::ptr_eq(h, &spawned))
            {
                let winner = SidecarLease::acquire(Arc::clone(winner));
                drop(map);
                spawned.shutdown().await;
                return Ok(winner);
            }
            map.insert(plugin.manifest.id.clone(), spawned)
        };
        if let Some(previous) = replaced {
            previous.shutdown().await;
        }
        self.ensure_idle_reaper();
        Ok(lease)
    }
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
