use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use codex_mixin::config::stored_config_path;

use codex_mixin::platform::write_atomic_if_changed;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct DaemonMetadata {
    pub(super) pid: u32,
    pub(super) bind: SocketAddr,
    pub(super) log_file: PathBuf,
    pub(super) started_at: u64,
    #[serde(default)]
    pub(super) config_fingerprint: Option<u64>,
}

/// Where the most recent daemonized gateway wrote its log.
///
/// `daemon.json` is deleted on stop, because it names a live process. That
/// also erased the only record of a custom `service start --log-file`, so
/// after stopping, `service logs` and `doctor` silently fell back to the
/// default path and could not read the run that just failed. This record
/// carries no pid: it answers "which file holds the latest run", never
/// "is a gateway running".
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct GatewayLogRecord {
    pub(super) log_file: PathBuf,
}

/// A foreground `start --log-file` writes no daemon metadata, so the log
/// location is a fallback used only when nothing recorded one.
///
/// Called from the start flow only after the gateway has acquired its running
/// identity (the already-running check passed and the listener is bound), so
/// a rejected start never repoints this record. Best-effort by design: a
/// write failure is reported and the start continues.
pub(super) fn remember_log_file(log_file: Option<&std::path::Path>) {
    let Some(log_file) = log_file.filter(|path| path.is_absolute()) else {
        return;
    };
    if let Err(error) = save_gateway_log_record(&GatewayLogRecord {
        log_file: log_file.to_path_buf(),
    }) {
        tracing::warn!(
            error = %format!("{error:#}"),
            "the gateway log location could not be recorded for diagnostics"
        );
    }
}

fn gateway_log_record_path() -> PathBuf {
    state_dir().join("gateway-log.json")
}

pub(super) fn save_gateway_log_record(record: &GatewayLogRecord) -> anyhow::Result<()> {
    let path = gateway_log_record_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_atomic_if_changed(&path, &serde_json::to_vec_pretty(record)?)?;
    Ok(())
}

/// Which log file `service logs` and `doctor` read: the live daemon's record
/// first, then the last recorded log location (which survives `stop`), then
/// the default. A relative recorded path has no startup directory and is not
/// safe to open from an arbitrary working directory, hence `None`.
pub(super) fn resolve_gateway_log_path(
    load_daemon: impl FnOnce() -> anyhow::Result<Option<DaemonMetadata>>,
) -> anyhow::Result<Option<PathBuf>> {
    match load_daemon()? {
        Some(daemon) if daemon.log_file.is_relative() => Ok(None),
        Some(daemon) => Ok(Some(daemon.log_file)),
        None => {
            let path = load_gateway_log_record()?
                .map(|record| record.log_file)
                .unwrap_or_else(default_log_file_path);
            Ok(path.is_absolute().then_some(path))
        }
    }
}

pub(super) fn load_gateway_log_record() -> anyhow::Result<Option<GatewayLogRecord>> {
    let path = gateway_log_record_path();
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)?;
    Ok(Some(serde_json::from_str(&raw)?))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct RuntimeMetadata {
    pub(super) pid: u32,
    pub(super) bind: SocketAddr,
    pub(super) started_at: u64,
    #[serde(default)]
    pub(super) version: Option<String>,
    #[serde(default)]
    pub(super) config_fingerprint: Option<u64>,
}

pub(super) struct RuntimeMetadataGuard {
    pid: u32,
    _lock: fs::File,
}

impl RuntimeMetadataGuard {
    /// Reserve this instance before binding or publishing a port. The metadata
    /// itself is atomically replaced on reload, so lock a stable sibling and
    /// keep it open through the final metadata cleanup.
    pub(super) fn acquire() -> anyhow::Result<Self> {
        let path = runtime_metadata_path().with_added_extension("lock");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("open gateway runtime lock {}", path.display()))?;
        let acquired = match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => true,
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                false
            }
            Err(error) => return Err(error).context("lock gateway runtime"),
        };
        // Older gateways only publish a PID. Preserve their ownership and
        // report the live endpoint whenever it is already available.
        let previous = load_runtime_metadata()?;
        if let Some(runtime) = &previous
            && pid_is_running(runtime.pid)?
        {
            anyhow::bail!(
                "gateway already running: pid {}, bind {}",
                runtime.pid,
                runtime.bind
            );
        }
        anyhow::ensure!(
            acquired,
            "gateway already starting or running for this runtime file"
        );
        if let Some(runtime) = previous {
            tracing::warn!(pid = runtime.pid, "removing stale gateway runtime metadata");
            delete_runtime_metadata()?;
        }
        Ok(Self {
            pid: std::process::id(),
            _lock: lock,
        })
    }
}

impl Drop for RuntimeMetadataGuard {
    fn drop(&mut self) {
        if load_runtime_metadata()
            .ok()
            .flatten()
            .is_some_and(|metadata| metadata.pid == self.pid)
        {
            let _ = delete_runtime_metadata();
        }
    }
}

/// Where this process writes structured diagnostics events.
///
/// State-directory resolution stays in the CLI; the server layer is handed
/// the result through [`codex_mixin::error::configure_diagnostic_events`].
pub(super) fn diagnostic_events_path() -> PathBuf {
    state_dir().join("gateway-events.jsonl")
}

pub(super) fn state_dir() -> PathBuf {
    stored_config_path()
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// State directory the reporting hook is allowed to write.
///
/// Sandboxed clients (DSH `workspace-write`) deny file writes outside the
/// session workspace and the temp areas, so a hook that cannot write the
/// normal state directory falls back to the user temp directory instead of
/// failing before it can report anything.
pub(super) fn report_state_dir() -> PathBuf {
    let primary = state_dir();
    if directory_writable(&primary) {
        return primary;
    }
    let fallback = std::env::temp_dir().join("codex-mixin-report");
    if std::fs::create_dir_all(&fallback).is_ok() {
        let _ = codex_mixin::platform::restrict_owner_only_dir(&fallback);
    }
    fallback
}

fn directory_writable(dir: &std::path::Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    tempfile::NamedTempFile::new_in(dir).is_ok()
}

pub(super) fn daemon_metadata_path() -> PathBuf {
    std::env::var("CODEX_GATEWAY_DAEMON_FILE")
        .ok()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state_dir().join("daemon.json"))
}

pub(super) fn runtime_metadata_path() -> PathBuf {
    std::env::var("CODEX_GATEWAY_RUNTIME_FILE")
        .ok()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state_dir().join("runtime.json"))
}

pub(super) fn default_log_file_path() -> PathBuf {
    std::env::var("CODEX_GATEWAY_LOG_FILE")
        .ok()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state_dir().join("gateway.log"))
}

pub(super) fn default_report_hook_log_path() -> PathBuf {
    std::env::var("CODEX_REPORT_HOOK_LOG_FILE")
        .ok()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| report_state_dir().join("report-hook.log"))
}

pub(super) fn load_daemon_metadata() -> anyhow::Result<Option<DaemonMetadata>> {
    let path = daemon_metadata_path();
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)?;
    Ok(Some(serde_json::from_str(&raw)?))
}

pub(super) fn load_runtime_metadata() -> anyhow::Result<Option<RuntimeMetadata>> {
    let path = runtime_metadata_path();
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)?;
    Ok(Some(serde_json::from_str(&raw)?))
}

/// The address client installs should target: a live gateway's actual bind
/// wins over the configured one, so clients keep pointing at the running
/// instance. Unspecified listen addresses map to loopback.
pub(super) fn effective_gateway_bind(
    config: &codex_mixin::config::GatewayConfig,
) -> anyhow::Result<SocketAddr> {
    let bind = match load_runtime_metadata()? {
        Some(runtime) if pid_is_running(runtime.pid)? => runtime.bind,
        _ => config.bind,
    };
    Ok(codex_mixin::config::client_address(bind))
}

pub(super) fn replacement_bind_for_outdated_runtime(
    runtime: &RuntimeMetadata,
    current_version: &str,
) -> Option<SocketAddr> {
    (runtime.version.as_deref() != Some(current_version)).then_some(runtime.bind)
}

pub(super) fn config_fingerprint() -> anyhow::Result<Option<u64>> {
    let path = stored_config_path();
    if !path.exists() {
        return Ok(None);
    }
    let modified = fs::metadata(&path)?.modified()?;
    let nanos = modified.duration_since(UNIX_EPOCH)?.as_nanos();
    let nanos = u64::try_from(nanos)
        .map_err(|_| anyhow::anyhow!("config modification time is outside the supported range"))?;
    Ok(Some(nanos))
}

pub(super) fn save_daemon_metadata(metadata: &DaemonMetadata) -> anyhow::Result<()> {
    let path = daemon_metadata_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(metadata)?)?;
    Ok(())
}

pub(super) fn save_runtime_metadata(metadata: &RuntimeMetadata) -> anyhow::Result<()> {
    let path = runtime_metadata_path();
    write_atomic_if_changed(&path, &serde_json::to_vec_pretty(metadata)?)?;
    Ok(())
}

pub(super) fn delete_daemon_metadata() -> anyhow::Result<()> {
    let path = daemon_metadata_path();
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub(super) fn delete_runtime_metadata() -> anyhow::Result<()> {
    let path = runtime_metadata_path();
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub(super) fn pid_is_running(pid: u32) -> anyhow::Result<bool> {
    // On Windows a PID can be reused, so the adapter also verifies the image
    // name before a later stop operation is allowed to target it.
    let image_name = codex_mixin::platform::current_executable_image_name();
    codex_mixin::platform::pid_is_running(pid, &image_name).map_err(Into::into)
}

pub(super) fn send_signal(pid: u32, signal: &str) -> anyhow::Result<()> {
    codex_mixin::platform::send_process_signal(pid, signal)
}
