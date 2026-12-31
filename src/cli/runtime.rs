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
    if let Ok(previous) = fs::metadata(&path) {
        // The atomic writer compares old contents. Never open a pipe or
        // device while the listener is publishing its ready state.
        anyhow::ensure!(
            previous.is_file(),
            "gateway log record is not a regular file"
        );
    }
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

pub(super) struct GatewayRecords {
    pub(super) daemon: Option<DaemonMetadata>,
    pub(super) runtime: Option<RuntimeMetadata>,
}

impl GatewayRecords {
    pub(super) fn published_child_bind(&self, pid: u32) -> Option<SocketAddr> {
        let daemon = self.daemon.as_ref()?;
        let runtime = self.runtime.as_ref()?;
        (daemon.pid == pid
            && runtime.pid == pid
            && daemon.bind == runtime.bind
            && daemon.started_at == runtime.started_at)
            .then_some(runtime.bind)
    }

    /// Only a matching daemon/runtime pair holding both lifetime locks can
    /// prove that its listener later retired independently of its process.
    pub(super) fn has_managed_listener(&self, pid: u32) -> anyhow::Result<bool> {
        if self.published_child_bind(pid).is_none() {
            return Ok(false);
        }
        for path in [runtime_metadata_path(), daemon_metadata_path()] {
            if try_lock_record(path)?.is_some() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Health and process probes run without a lock. The config fingerprint
    /// can change on a hot reload without changing the listener's identity.
    pub(super) fn ensure_current(&self) -> anyhow::Result<()> {
        self.ensure_same_owner(&read_records()?)
    }

    pub(super) fn ensure_same_owner(&self, current: &Self) -> anyhow::Result<()> {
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
    try_read_records()?.context("gateway is publishing its endpoint. Retry the command shortly.")
}

pub(super) fn try_read_records() -> anyhow::Result<Option<GatewayRecords>> {
    let publication = open_publication_lock()?;
    match fs2::FileExt::try_lock_shared(&publication) {
        Ok(()) => Ok(Some(GatewayRecords {
            daemon: load_daemon_metadata()?,
            runtime: load_runtime_metadata()?,
        })),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(None)
        }
        Err(error) => Err(error).context("read gateway metadata under publication lock"),
    }
}

// Both records are atomically replaced and their paths can be overridden
// independently. Never remove the stable siblings or wait for a live owner.
fn try_lock_records() -> anyhow::Result<Option<Vec<fs::File>>> {
    let mut locks = Vec::new();
    for record in [runtime_metadata_path(), daemon_metadata_path()] {
        let Some(lock) = try_lock_record(record)? else {
            return Ok(None);
        };
        locks.push(lock);
    }
    Ok(Some(locks))
}

fn try_lock_record(record: PathBuf) -> anyhow::Result<Option<fs::File>> {
    let lock = open_metadata_lock(record.with_added_extension("lock"))?;
    match fs2::FileExt::try_lock_exclusive(&lock) {
        Ok(()) => Ok(Some(lock)),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(None)
        }
        Err(error) => Err(error).context("lock gateway metadata"),
    }
}

/// A new listener may already hold a lifetime lock without having published
/// its PID yet. Observe the records while holding both locks or report busy.
pub(super) fn records_if_listener_locks_free() -> anyhow::Result<Option<GatewayRecords>> {
    let Some(_locks) = try_lock_records()? else {
        return Ok(None);
    };
    read_records().map(Some)
}

pub(super) fn listener_slot_is_vacant() -> anyhow::Result<bool> {
    Ok(records_if_listener_locks_free()?
        .is_some_and(|current| current.daemon.is_none() && current.runtime.is_none()))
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
        after_publication: impl FnOnce(),
    ) -> anyhow::Result<()> {
        // The supervisor must see an established daemon only after the listener
        // has committed both records and attempted its diagnostic publication.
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
        after_publication();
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

/// A stop can leave records; clear only the exact generation recorded for the update
/// after both listener ownership locks have been released.
pub(super) fn vacated_update(pid: u32, born: u64, bind: SocketAddr) -> anyhow::Result<bool> {
    let Some(_locks) = try_lock_records()? else {
        return Ok(false);
    };
    let current = read_records()?;
    if current
        .runtime
        .as_ref()
        .is_some_and(|r| r.pid != pid || r.started_at != born || r.bind != bind)
        || current
            .daemon
            .as_ref()
            .is_some_and(|d| d.pid != pid || d.started_at != born || d.bind != bind)
    {
        return Ok(false);
    }
    if current.daemon.is_none() && current.runtime.is_none() {
        return Ok(
            codex_mixin::platform::supports_listener_retirement_before_process_exit()
                || !pid_is_running(pid)?,
        );
    }
    if pid_is_running(pid)? {
        return Ok(false);
    }
    remove_records(|id| Ok(id == pid))?;
    Ok(true)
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
