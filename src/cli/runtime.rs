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

pub(super) struct GatewayRecords {
    pub(super) daemon: Option<DaemonMetadata>,
    pub(super) runtime: Option<RuntimeMetadata>,
}

impl GatewayRecords {
    /// Health and process probes run without a lock. The config fingerprint
    /// can change on a hot reload without changing the listener's identity.
    pub(super) fn ensure_current(&self) -> anyhow::Result<()> {
        fn daemon_owner(record: &DaemonMetadata) -> (u32, u64, SocketAddr, &std::path::Path) {
            (record.pid, record.started_at, record.bind, &record.log_file)
        }
        fn runtime_owner(record: &RuntimeMetadata) -> (u32, u64, SocketAddr, Option<&str>) {
            (
                record.pid,
                record.started_at,
                record.bind,
                record.version.as_deref(),
            )
        }
        let current = read_records()?;
        anyhow::ensure!(
            self.daemon.as_ref().map(daemon_owner) == current.daemon.as_ref().map(daemon_owner)
                && self.runtime.as_ref().map(runtime_owner)
                    == current.runtime.as_ref().map(runtime_owner),
            "gateway owner changed while checking its status. Retry the command."
        );
        Ok(())
    }
}

pub(super) struct RuntimeMetadataGuard {
    pid: u32,
    _locks: Vec<fs::File>,
}

fn open_metadata_lock(path: PathBuf) -> anyhow::Result<fs::File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("open gateway metadata lock {}", path.display()))
}

fn open_publication_lock() -> anyhow::Result<fs::File> {
    open_metadata_lock(daemon_metadata_path().with_added_extension("publish-lock"))
}

/// A supervisor must distinguish a genuinely missing runtime record from
/// the gap between the two atomic writes. Release the read lock before any
/// PID probes, signals or waits for the listener to exit.
pub(super) fn read_records() -> anyhow::Result<GatewayRecords> {
    let publication = open_publication_lock()?;
    match fs2::FileExt::try_lock_shared(&publication) {
        Ok(()) => Ok(GatewayRecords {
            daemon: load_daemon_metadata()?,
            runtime: load_runtime_metadata()?,
        }),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            anyhow::bail!("gateway is publishing its endpoint. Retry the command shortly.")
        }
        Err(error) => Err(error).context("read gateway metadata under publication lock"),
    }
}

// Both records are atomically replaced and their paths can be overridden
// independently. Never remove the stable siblings or wait for a live owner.
fn try_lock_records() -> anyhow::Result<Option<Vec<fs::File>>> {
    let mut locks = Vec::new();
    for record in [runtime_metadata_path(), daemon_metadata_path()] {
        let lock = open_metadata_lock(record.with_added_extension("lock"))?;
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => locks.push(lock),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                return Ok(None);
            }
            Err(error) => return Err(error).context("lock gateway metadata"),
        }
    }
    Ok(Some(locks))
}

impl RuntimeMetadataGuard {
    pub(super) fn acquire() -> anyhow::Result<Self> {
        let locks = try_lock_records()?;
        // An older process may hold no locks and have only one record left.
        let runtime = load_runtime_metadata()?;
        let daemon = load_daemon_metadata()?;
        for (pid, bind) in [
            runtime.as_ref().map(|record| (record.pid, record.bind)),
            daemon.as_ref().map(|record| (record.pid, record.bind)),
        ]
        .into_iter()
        .flatten()
        {
            anyhow::ensure!(
                !pid_is_running(pid)?,
                "gateway already running: pid {pid}, bind {bind}"
            );
        }
        let locks = locks.context("gateway already starting or running for this instance")?;
        if runtime.is_some() {
            fs::remove_file(runtime_metadata_path())?;
        }
        if daemon.is_some() {
            fs::remove_file(daemon_metadata_path())?;
        }
        Ok(Self {
            pid: std::process::id(),
            _locks: locks,
        })
    }

    /// Only the listening process publishes metadata. The short-lived
    /// supervisor must never overwrite a successor after a delayed wake-up.
    pub(super) fn publish(
        &self,
        runtime: &RuntimeMetadata,
        log_file: Option<PathBuf>,
    ) -> anyhow::Result<()> {
        // Keep this guard through the runtime write. Foreground listeners
        // and reloads publish just one atomic record.
        let publication;
        if let Some(log_file) = log_file {
            publication = open_publication_lock()?;
            fs2::FileExt::lock_exclusive(&publication).context("publish gateway metadata")?;
            let daemon = DaemonMetadata {
                pid: self.pid,
                bind: runtime.bind,
                log_file,
                started_at: runtime.started_at,
                config_fingerprint: runtime.config_fingerprint,
            };
            write_atomic_if_changed(
                &daemon_metadata_path(),
                &serde_json::to_vec_pretty(&daemon)?,
            )?;
        }
        write_atomic_if_changed(
            &runtime_metadata_path(),
            &serde_json::to_vec_pretty(runtime)?,
        )?;
        Ok(())
    }
}

impl Drop for RuntimeMetadataGuard {
    fn drop(&mut self) {
        if let Err(error) = remove_records(|pid| Ok(pid == self.pid)) {
            tracing::warn!(%error, "could not remove gateway metadata on exit");
        }
    }
}

/// A stop or repair can resume after another gateway has taken over. Acquire
/// the same locks as a listener and re-read both records before removing any.
pub(super) fn clean_stale_gateway_metadata(
    stopped: Option<u32>,
) -> anyhow::Result<Vec<&'static str>> {
    let Some(_locks) = try_lock_records()? else {
        return Ok(Vec::new());
    };
    remove_records(|pid| Ok(stopped.is_none_or(|target| target == pid) && !pid_is_running(pid)?))
}

fn remove_records(
    removable: impl Fn(u32) -> anyhow::Result<bool>,
) -> anyhow::Result<Vec<&'static str>> {
    let mut removed = Vec::new();
    for (pid, path, name) in [
        (
            load_runtime_metadata()?.map(|record| record.pid),
            runtime_metadata_path(),
            "runtime.json",
        ),
        (
            load_daemon_metadata()?.map(|record| record.pid),
            daemon_metadata_path(),
            "daemon.json",
        ),
    ] {
        let Some(pid) = pid else { continue };
        if removable(pid)? {
            fs::remove_file(path)?;
            removed.push(name);
        }
    }
    Ok(removed)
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
    match fs::read(path) {
        Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn load_runtime_metadata() -> anyhow::Result<Option<RuntimeMetadata>> {
    let path = runtime_metadata_path();
    match fs::read(path) {
        Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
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

pub(super) fn pid_is_running(pid: u32) -> anyhow::Result<bool> {
    // On Windows a PID can be reused, so the adapter also verifies the image
    // name before a later stop operation is allowed to target it.
    let image_name = codex_mixin::platform::current_executable_image_name();
    codex_mixin::platform::pid_is_running(pid, &image_name).map_err(Into::into)
}

pub(super) fn send_signal(pid: u32, signal: &str) -> anyhow::Result<()> {
    codex_mixin::platform::send_process_signal(pid, signal)
}
