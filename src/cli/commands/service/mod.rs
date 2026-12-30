use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use codex_mixin::application::lifecycle::{
    GatewayLifecycleAction, GatewayObservation, gateway_lifecycle_action,
};
use codex_mixin::config::{GatewayConfig, load_stored_config, save_stored_config};
use codex_mixin::error::ErrorReason;
use codex_mixin::platform::{
    DesktopNotification, StartupServiceSpec, StartupServiceStatus, install_startup_service,
    remove_startup_service, show_notification, start_startup_service, startup_service_status,
    stop_startup_service,
};
use codex_mixin::provider::{PROVIDER_MODEL_REFRESH_INTERVAL, ProviderModelSource};
use codex_mixin::server::{LiveGateway, ServeExit, serve_with_remote};
use codex_mixin::web_search::WebSearchCapabilities;

use crate::cli::commands::connect::codex::{
    codex_home_path, managed_catalog_summary, reconcile_managed_skills,
    refresh_managed_codex_catalog_with_capabilities, refresh_managed_official_codex_catalog,
    resolve_codex_config_path, sync_managed_codex_gateway_base_url,
};
use crate::cli::commands::status::{GatewaySnapshot, gateway_snapshot};
use crate::cli::runtime::{
    GatewayRecords, RuntimeMetadata, RuntimeMetadataGuard, config_fingerprint,
    default_log_file_path, pid_is_running, read_records, remember_log_file,
};

mod daemon;
pub(crate) mod listener;
mod logging;

const GATEWAY_READINESS_ATTEMPTS: usize = 90;
const GATEWAY_READINESS_DELAY: Duration = Duration::from_secs(1);
const GATEWAY_STOP_ATTEMPTS: usize = 20;
const GATEWAY_STOP_DELAY: Duration = Duration::from_millis(250);

/// Marks the beginning of this gateway's run in the structured event file.
///
/// Written only once the runtime identity is held, so diagnostics attribute a
/// certificate failure to the run that observed it instead of a previous one.
fn record_gateway_run_started() {
    codex_mixin::error::record_diagnostic_event(&codex_mixin::error::DiagnosticEvent {
        event: codex_mixin::error::GATEWAY_RUN_STARTED_EVENT,
        module: "codex_mixin::cli::commands::service",
        message: "gateway run started",
    });
}

/// Run blocking OS-tool and process-control work off the async runtime.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("join gateway service task")?
}

/// Executable and log path the supervised gateway runs with.
#[derive(Clone)]
struct ServiceCommandLine {
    executable: PathBuf,
    log_file: PathBuf,
    config_path: PathBuf,
    saved_location: Option<PathBuf>,
    codex_home: Option<PathBuf>,
}

impl ServiceCommandLine {
    fn current() -> anyhow::Result<Self> {
        let codex_home = std::env::var_os("CODEX_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .map(std::path::absolute)
            .transpose()?;
        Ok(Self {
            executable: std::env::current_exe().context("resolve gateway executable")?,
            log_file: crate::cli::runtime::default_log_file_path(),
            config_path: std::path::absolute(codex_mixin::config::stored_config_path())?,
            saved_location: (codex_mixin::application::location::location_source() == "saved")
                .then(codex_mixin::platform::mixin_location_file)
                .transpose()?,
            codex_home,
        })
    }

    async fn status(&self) -> anyhow::Result<StartupServiceStatus> {
        let command = self.clone();
        blocking(move || startup_service_status(&command.spec())).await
    }

    async fn install(&self) -> anyhow::Result<()> {
        let command = self.clone();
        blocking(move || install_startup_service(&command.spec())).await
    }

    // A denied refresh uses the existing session-daemon fallback, without
    // treating other service-manager failures as a successful installation.
    async fn install_for_restart(&self) -> anyhow::Result<bool> {
        match self.install().await {
            Ok(()) => Ok(true),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) =>
            {
                tracing::warn!(error = %error, "startup service update denied; using the session daemon");
                crate::cli::progress_step(
                    "Gateway startup service update denied. Using a background gateway for this session.",
                );
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn spec(&self) -> StartupServiceSpec<'_> {
        StartupServiceSpec {
            executable: &self.executable,
            log_file: &self.log_file,
            config_path: &self.config_path,
            saved_location: self.saved_location.as_deref(),
            codex_home: self.codex_home.as_deref(),
        }
    }
}

/// Leave exactly one gateway running with this CLI's version, migrating a
/// daemon or stale startup definition under the service manager when the user
/// enabled startup at login. Also performs first-run model discovery for
/// providers that have never been refreshed.
pub(crate) async fn ensure_ready() -> anyhow::Result<()> {
    ensure_gateway_ready(false).await
}

/// Upgrade a running gateway only while it is idle. A late request or a
/// manually stopped gateway leaves the current process state untouched.
pub(in crate::cli) async fn ensure_ready_if_idle() -> anyhow::Result<()> {
    ensure_gateway_ready(true).await
}

async fn ensure_gateway_ready(if_idle: bool) -> anyhow::Result<()> {
    if !if_idle {
        adopt_local_logins_or_log();
    }
    let config = GatewayConfig::from_stored_config().context("load gateway configuration")?;
    if !if_idle {
        initialize_provider_models(&config).await;
    }
    let command = ServiceCommandLine::current()?;
    let service = command.status().await?;
    let snapshot = gateway_snapshot(&config).await?;
    if if_idle {
        return handoff_after_update(&command, service, snapshot, &config).await;
    }
    let action = gateway_lifecycle_action(GatewayObservation {
        gateway_healthy: snapshot.healthy(),
        process_alive: snapshot.process_alive(),
        gateway_version: snapshot.running_version.as_deref(),
        daemon_running: snapshot.daemon_running(),
        service_installed: service.installed,
        service_current: service.current,
        service_loaded: service.loaded,
        current_version: env!("CARGO_PKG_VERSION"),
    });
    match action {
        GatewayLifecycleAction::KeepReady => return Ok(()),
        GatewayLifecycleAction::RestartManaged | GatewayLifecycleAction::StartManaged => {
            let keep_daemon_if_denied = !service.loaded
                && !service.current
                && snapshot.daemon_running()
                && snapshot.healthy()
                && snapshot.running_version.as_deref() == Some(env!("CARGO_PKG_VERSION"));
            restart_under_service(
                &command,
                service,
                Some(snapshot.records),
                keep_daemon_if_denied,
            )
            .await?;
        }
        GatewayLifecycleAction::RestartDaemon => {
            stop_all_gateways(service, Some(snapshot.records)).await?;
            start_gateway_daemon().await?;
        }
        GatewayLifecycleAction::StartDaemon => {
            let daemon_config = config.clone();
            blocking(move || {
                daemon::start_from_records(snapshot.records, None, None, &daemon_config, true)
            })
            .await?;
        }
    }
    wait_for_gateway_ready(&config).await
}

/// The desktop is already updated. Keep its pre-install quiet period out of
/// this handoff: one completed request per half hour must not pin the old CLI.
async fn handoff_after_update(
    command: &ServiceCommandLine,
    service: StartupServiceStatus,
    snapshot: GatewaySnapshot,
    config: &GatewayConfig,
) -> anyhow::Result<()> {
    if !snapshot.healthy()
        || snapshot.activity["active_requests"].as_u64() != Some(0)
        || snapshot.activity["idle_seconds"].as_u64().is_none()
    {
        return Ok(());
    }
    let current = semver::Version::parse(env!("CARGO_PKG_VERSION"))?;
    let Some(old) = snapshot
        .running_version
        .as_deref()
        .and_then(|v| semver::Version::parse(v).ok())
    else {
        return Ok(());
    };
    if !old.cmp_precedence(&current).is_lt() {
        return Ok(());
    }

    if snapshot.records.daemon.is_some() {
        let address = snapshot.bind;
        // Keep automatic allocation when it originally selected the saved
        // address; explicit out-of-range addresses must not silently move.
        let bind = (config.bind != address || !listener::automatic_port(address.port()))
            .then_some(address);
        let restarted =
            blocking(move || daemon::handoff_after_update(&snapshot.records, bind)).await?;
        if !restarted {
            return Ok(());
        }
    } else if service.installed && service.loaded {
        // Only the manager may stop its job. A foreground CLI can share the
        // same configuration without belonging to that job: never signal it.
        blocking(move || {
            snapshot.records.ensure_current()?;
            stop_startup_service()
        })
        .await?;
        wait_for_gateway_stopped().await?;
        if !service.current && !command.install_for_restart().await? {
            start_gateway_daemon().await?;
        } else {
            blocking(start_startup_service).await?;
        }
    } else {
        return Ok(());
    }

    wait_for_gateway_ready(config).await
}

/// A headless installation can serve the panel before the first provider is
/// committed. Only an empty inventory waits. Startup still reloads the strict
/// configuration, even if the file changes between inspection and start.
pub(in crate::cli) async fn wait_for_provider() -> anyhow::Result<()> {
    // Keep the original Docker setup cadence without launching a CLI per poll.
    const SETUP_POLL_INTERVAL: Duration = Duration::from_secs(5);
    let mut announced = false;
    loop {
        let configured = blocking(|| {
            // Use the startup reader for an existing volume. A lock or parse
            // failure must surface even when there are no stored providers.
            let stored = match load_stored_config()? {
                Some(stored) => stored,
                None => codex_mixin::config::effective_stored_config()?,
            };
            let providers =
                codex_mixin::application::provider::runtime_providers(stored.providers)?;
            Ok(!providers.is_empty())
        })
        .await?;
        if configured {
            return Ok(());
        }
        if !announced {
            eprintln!(
                "The gateway is waiting for the first provider. It will start automatically when you add one in the control panel."
            );
            announced = true;
        }
        tokio::time::sleep(SETUP_POLL_INTERVAL).await;
    }
}

/// Start the gateway the way the user's autostart choice implies: through the
/// service manager when startup at login is enabled, otherwise as a daemon.
/// Never changes the autostart choice.
pub(crate) async fn start_managed() -> anyhow::Result<()> {
    ensure_ready().await
}

/// Stop every local gateway instance, keeping the startup definition.
pub(crate) async fn stop_managed(allow_codex_disconnect: bool) -> anyhow::Result<()> {
    crate::cli::commands::connect::codex::ensure_codex_allows_gateway_stop(allow_codex_disconnect)?;
    let service = ServiceCommandLine::current()?.status().await?;
    stop_all_gateways(service, None).await
}

/// Restart under the service manager when autostart is enabled, otherwise as
/// a daemon, then wait for readiness.
pub(crate) async fn restart_managed() -> anyhow::Result<()> {
    adopt_local_logins_or_log();
    let config = GatewayConfig::from_stored_config().context("load gateway configuration")?;
    let command = ServiceCommandLine::current()?;
    let service = command.status().await?;
    if service.installed {
        restart_under_service(&command, service, None, false).await?;
    } else {
        stop_all_gateways(service, None).await?;
        start_gateway_daemon().await?;
    }
    wait_for_gateway_ready(&config).await
}

/// Whether the gateway starts at login.
pub(crate) async fn autostart_enabled() -> anyhow::Result<bool> {
    Ok(ServiceCommandLine::current()?.status().await?.installed)
}

/// Rebind an existing login job even when the user had stopped the gateway.
/// Unlike `ensure`, relocation must not change whether it is running.
pub(in crate::cli) async fn restore_location(
    installed: bool,
    running: Option<SocketAddr>,
) -> anyhow::Result<()> {
    if installed {
        ServiceCommandLine::current()?.install().await?;
    }
    if let Some(bind) = running {
        let config = GatewayConfig::from_stored_config()?;
        if installed {
            blocking(start_startup_service).await?;
        } else {
            // Preserve an explicitly chosen port even outside the automatic
            // allocator's range: clients still refer to this endpoint.
            let daemon_config = config.clone();
            blocking(move || start_daemon(Some(bind), None, &daemon_config, true)).await?;
        }
        wait_for_gateway_ready(&config).await?;
    }
    Ok(())
}

/// Enable or disable gateway startup at login. Enabling moves the gateway
/// under the service manager and starts it; disabling removes the definition
/// and keeps a previously running gateway running as a daemon.
pub(crate) async fn set_autostart(enabled: bool) -> anyhow::Result<()> {
    let command = ServiceCommandLine::current()?;
    let service = command.status().await?;
    if enabled {
        if service.installed && service.current {
            return ensure_ready().await;
        }
        let config = GatewayConfig::from_stored_config().context("load gateway configuration")?;
        // A denied update of an idle startup job must not stop a working daemon.
        if !service.loaded {
            command.install().await?;
        }
        stop_all_gateways(service, None).await?;
        if service.loaded {
            command.install().await?;
        }
        blocking(start_startup_service).await?;
        return wait_for_gateway_ready(&config).await;
    }
    if !service.installed && !service.loaded {
        return Ok(());
    }
    let config = match load_stored_config()? {
        Some(stored) if !stored.providers.is_empty() => Some(GatewayConfig::from_stored_config()?),
        _ => None,
    };
    let supervised_gateway_running = match &config {
        Some(config) => {
            let snapshot = gateway_snapshot(config).await?;
            snapshot.healthy() && !snapshot.daemon_running()
        }
        None => false,
    };
    blocking(remove_startup_service).await?;
    let Some(config) = config.filter(|_| supervised_gateway_running) else {
        return Ok(());
    };
    wait_for_gateway_stopped().await?;
    start_gateway_daemon().await?;
    wait_for_gateway_ready(&config).await
}

async fn restart_under_service(
    command: &ServiceCommandLine,
    service: StartupServiceStatus,
    mut observed: Option<GatewayRecords>,
    keep_daemon_if_denied: bool,
) -> anyhow::Result<()> {
    if !keep_daemon_if_denied {
        stop_all_gateways(service, observed.take()).await?;
    }
    if !service.current && !command.install_for_restart().await? {
        if keep_daemon_if_denied {
            return Ok(());
        }
        return start_gateway_daemon().await;
    }
    if keep_daemon_if_denied {
        stop_all_gateways(service, observed).await?;
    }
    blocking(start_startup_service).await
}

/// Stop the service-manager job and any daemon or foreground gateway recorded
/// in runtime metadata, then wait until no recorded gateway process remains.
async fn stop_all_gateways(
    service: StartupServiceStatus,
    observed: Option<GatewayRecords>,
) -> anyhow::Result<()> {
    blocking(move || {
        if service.installed || service.loaded {
            if let Some(records) = &observed {
                records.ensure_current()?;
            }
            stop_startup_service()?;
        }
        // An automatic restart is authorized only for the owner we probed.
        // An explicit stop selects the current records at command time.
        let records = match observed {
            Some(records) => records,
            None => read_records()?,
        };
        daemon::stop_with_output(records, false, true)
    })
    .await?;
    wait_for_gateway_stopped().await
}

async fn start_gateway_daemon() -> anyhow::Result<()> {
    // After a stop, let the child claim the vacant slot. A concurrent
    // successor must not become a fresh replacement target.
    blocking(|| daemon::spawn_daemon(None, default_log_file_path(), true)).await
}

async fn initialize_provider_models(config: &GatewayConfig) {
    for provider in config.providers.iter().filter(|provider| {
        provider.enabled
            && provider.cached_models.is_empty()
            && provider.models_refreshed_at_ms.is_none()
    }) {
        if let Err(error) =
            crate::cli::commands::providers::discover_models_with_output(&provider.id, true).await
        {
            tracing::warn!(
                provider_id = %provider.id,
                error = %format!("{error:#}"),
                "initial provider model discovery failed"
            );
        }
    }
}

async fn wait_for_gateway_ready(config: &GatewayConfig) -> anyhow::Result<()> {
    let mut last_failure = "gateway has not reported a healthy status".to_owned();
    for attempt in 0..GATEWAY_READINESS_ATTEMPTS {
        match gateway_snapshot(config).await {
            Ok(snapshot) => match snapshot.health_error {
                None if snapshot.running_version.as_deref() == Some(env!("CARGO_PKG_VERSION")) => {
                    return Ok(());
                }
                None => {
                    last_failure = format!(
                        "gateway version is {}; expected {}",
                        snapshot.running_version.as_deref().unwrap_or("unknown"),
                        env!("CARGO_PKG_VERSION")
                    )
                }
                Some(error) => last_failure = error,
            },
            Err(error) => last_failure = format!("{error:#}"),
        }
        if attempt + 1 < GATEWAY_READINESS_ATTEMPTS {
            tokio::time::sleep(GATEWAY_READINESS_DELAY).await;
        }
    }
    anyhow::bail!(ErrorReason::GatewayStartFailed.error(format!(
        "gateway did not become ready within 90 seconds: {last_failure}"
    )))
}

async fn wait_for_gateway_stopped() -> anyhow::Result<()> {
    for _ in 0..GATEWAY_STOP_ATTEMPTS {
        let running = blocking(|| {
            let records = read_records()?;
            let recorded = [
                records.runtime.map(|runtime| runtime.pid),
                records.daemon.map(|daemon| daemon.pid),
            ];
            for pid in recorded.into_iter().flatten() {
                if pid_is_running(pid)? {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await?;
        if !running {
            return Ok(());
        }
        tokio::time::sleep(GATEWAY_STOP_DELAY).await;
    }
    anyhow::bail!(
        ErrorReason::GatewayStopFailed
            .error("gateway did not stop within 5 seconds; refusing to start a duplicate")
    )
}

pub(in crate::cli) use daemon::{logs, restart, start_daemon, stop};
pub(in crate::cli) use logging::init_tracing;
use logging::log_gateway_configuration;

pub(in crate::cli) const CODEX_CATALOG_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
pub(in crate::cli) const OFFICIAL_CODEX_CATALOG_REFRESH_INTERVAL: Duration =
    Duration::from_secs(6 * 60 * 60);
const AGY_MODEL_REFRESH_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Longest wait before a provider whose model refresh keeps failing is tried again.
const PROVIDER_MODEL_REFRESH_BACKOFF_CAP: Duration = Duration::from_secs(5 * 60);
/// How often the client-credential watch checks the stored configuration timestamp.
const RUNTIME_CONFIG_WATCH_INTERVAL: Duration = Duration::from_secs(2);
// When ~/.codex/auth.json is absent, poll Keychain-backed Codex login changes
// every 5 watcher ticks (10 seconds) to avoid spawning `security` every 2s.
const CODEX_KEYCHAIN_POLL_EVERY_TICKS: u32 = 5;

/// `mtime + len` of one input file. Missing files stay `None`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CatalogFileStamp {
    modified_nanos: u128,
    len: u64,
}

/// Inputs the periodic Codex catalog refresh reads. When every stamp is
/// unchanged the tick can return without reading or parsing anything.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CatalogRefreshStamp {
    files: [Option<CatalogFileStamp>; 4],
}

fn catalog_file_stamp(metadata: &std::fs::Metadata) -> Option<CatalogFileStamp> {
    let modified_nanos = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(CatalogFileStamp {
        modified_nanos,
        len: metadata.len(),
    })
}

async fn catalog_refresh_stamp(config_path: &Path) -> Option<CatalogRefreshStamp> {
    let stored = codex_mixin::config::stored_config_path();
    let state_dir = stored
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let paths = [
        stored,
        state_dir.join("web-search-capabilities.json"),
        state_dir.join("provider-capabilities.json"),
        config_path.to_path_buf(),
    ];
    let mut files = [None; 4];
    for (slot, path) in files.iter_mut().zip(paths) {
        *slot = match tokio::fs::metadata(&path).await {
            Ok(metadata) => Some(catalog_file_stamp(&metadata)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            // An unreadable stat cannot prove the inputs are unchanged, so
            // report "unknown" and let the caller refresh.
            Err(_) => return None,
        };
    }
    Some(CatalogRefreshStamp { files })
}

struct ProviderModelRefreshTarget {
    id: String,
    display_name: String,
    is_agy: bool,
}

/// Only the comparison copy excludes metadata used by the discovery scheduler
/// or standalone report hook. The stored revision retains those fields.
fn serving_view(mut config: GatewayConfig) -> GatewayConfig {
    for provider in config
        .providers
        .iter_mut()
        .chain(config.default_openai_provider.as_mut())
    {
        provider.clear_non_serving_metadata();
    }
    config
}

async fn async_config_fingerprint() -> anyhow::Result<Option<u64>> {
    let path = codex_mixin::config::stored_config_path();
    let metadata = match tokio::fs::metadata(&path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let modified = metadata.modified()?;
    let nanos = modified.duration_since(UNIX_EPOCH)?.as_nanos();
    let nanos = u64::try_from(nanos)
        .map_err(|_| anyhow::anyhow!("config modification time is outside the supported range"))?;
    Ok(Some(nanos))
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum CodexAuthFingerprint {
    File(u64, u64),
    Keychain(Option<String>),
}

async fn async_codex_auth_fingerprint(
    previous: Option<&CodexAuthFingerprint>,
    keychain_tick: &mut u32,
) -> anyhow::Result<CodexAuthFingerprint> {
    let path = codex_mixin::platform::oauth::codex_auth_path();
    match tokio::fs::metadata(&path).await {
        Ok(metadata) => {
            *keychain_tick = 0;
            let modified = metadata.modified()?;
            let nanos = u64::try_from(modified.duration_since(UNIX_EPOCH)?.as_nanos())
                .map_err(|_| anyhow::anyhow!("codex auth modification time is out of range"))?;
            Ok(CodexAuthFingerprint::File(nanos, metadata.len()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            *keychain_tick = keychain_tick.saturating_add(1);
            let should_probe = previous.is_none()
                || matches!(previous, Some(CodexAuthFingerprint::File(_, _)))
                || *keychain_tick >= CODEX_KEYCHAIN_POLL_EVERY_TICKS;
            if should_probe {
                *keychain_tick = 0;
                let fingerprint =
                    blocking(codex_mixin::provider::probe_external_codex_fingerprint).await?;
                Ok(CodexAuthFingerprint::Keychain(fingerprint))
            } else {
                Ok(previous
                    .cloned()
                    .unwrap_or(CodexAuthFingerprint::Keychain(None)))
            }
        }
        Err(error) => Err(error.into()),
    }
}

// Keep validators in memory for exactly the life of this client. A fresh
// client always reads the full directory, including its current permissions.
type RemoteRevisions = std::collections::HashMap<String, (std::time::Instant, Option<String>)>;

async fn sync_remote_catalogs(
    targets: Vec<(String, Duration)>,
    scheduled: std::time::Instant,
    mut revisions: RemoteRevisions,
    managed: bool,
) -> RemoteRevisions {
    use futures_util::{StreamExt, stream};

    revisions.retain(|id, _| targets.iter().any(|(current, _)| current == id));
    let due = targets
        .into_iter()
        .filter_map(|(id, period)| {
            let known = revisions.get(&id);
            if known.is_some_and(|(last, _)| scheduled.duration_since(*last) < period) {
                return None;
            }
            Some((id, known.and_then(|(_, tag)| tag.clone())))
        })
        .collect::<Vec<_>>();
    // Match the existing quota fan-out; a slow gateway must not hold up
    // another gateway or the live configuration watcher.
    const MAX_CONCURRENT_DIRECTORIES: usize = 4;
    let updates = stream::iter(due)
        .map(|(id, tag)| async move {
            let result = codex_mixin::application::provider::remote::refresh(id.clone(), tag).await;
            (id, result)
        })
        .buffer_unordered(MAX_CONCURRENT_DIRECTORIES);
    tokio::pin!(updates);
    let mut changed = false;
    while let Some((id, result)) = updates.next().await {
        let tag = match result {
            Ok((tag, updated)) => {
                changed |= updated;
                tag
            }
            Err(error) => {
                tracing::warn!(provider_id = id, %error, "could not refresh remote models");
                None
            }
        };
        revisions.insert(id, (scheduled, tag));
    }
    if managed {
        refresh_client_models_after_change(changed).await;
    }
    revisions
}

pub(in crate::cli) async fn watch_runtime_config(
    live: &mut LiveGateway,
    config: GatewayConfig,
    mut metadata: Option<(RuntimeMetadata, Arc<RuntimeMetadataGuard>)>,
    mut official_changes: tokio::sync::watch::Receiver<u64>,
) -> ServeExit {
    use futures_util::StreamExt;
    let bind = config.bind;
    let mut served = serving_view(config);
    // An initial read catches a save that raced with startup.
    let mut observed = None;
    let mut observed_codex: Option<CodexAuthFingerprint> = None;
    let mut keychain_tick = 0u32;
    let mut pending_official = false;
    let mut catalog_task_running = true;
    // Encrypted shares notify over an authenticated multiplexed stream.
    let mut relays = codex_mixin::application::provider::remote::RelayCatalogs::default();
    let (catalog_tx, mut catalog_rx) = tokio::sync::mpsc::channel(1);
    relays.reconcile(&served, &catalog_tx);
    // Direct LAN and HTTPS gateways retain their configured refresh interval.
    // Keep slow VPS requests out of both the reload loop and local discovery.
    let cadence = Duration::from_secs(codex_mixin::provider::MIN_MODEL_REFRESH_INTERVAL_SECONDS);
    let mut remote_tick = tokio::time::interval(cadence);
    remote_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pending = futures_util::stream::FuturesUnordered::new();
    let mut revisions = RemoteRevisions::new();
    let mut interval = tokio::time::interval(RUNTIME_CONFIG_WATCH_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            Some(()) = catalog_rx.recv() => {
                refresh_client_models_after_change(metadata.is_some()).await;
                continue;
            }
            Some(next) = pending.next(), if !pending.is_empty() => {
                revisions = next;
                continue;
            }
            scheduled = remote_tick.tick(), if pending.is_empty() => {
                let targets = served.providers.iter()
                    .filter(|p| p.enabled && p.is_remote_mixin() && !p.is_relay_mixin() && p.model_refresh.is_none_or(|policy| policy.enabled))
                    .map(|p| (p.id.clone(), p.model_refresh.map_or(cadence, |policy| Duration::from_secs(policy.interval_seconds))))
                    .collect::<Vec<_>>();
                if targets.is_empty() {
                    revisions.clear();
                } else {
                    pending.push(sync_remote_catalogs(targets, scheduled.into_std(),
                        std::mem::take(&mut revisions), metadata.is_some()));
                }
                continue;
            }
            changed = official_changes.changed(), if catalog_task_running => {
                if changed.is_err() {
                    catalog_task_running = false;
                    continue;
                }
                // The account catalog is stored separately from config.json.
                pending_official = true;
            }
        }
        let applied = async {
            let mut stamp = async_config_fingerprint().await?;
            // Foreground servers follow saved provider edits, including a
            // freshly synchronized remote directory. Only a managed service
            // reconciles the host's Codex account and keychain.
            let codex_stamp = if metadata.is_some() {
                Some(
                    async_codex_auth_fingerprint(observed_codex.as_ref(), &mut keychain_tick)
                        .await?,
                )
            } else {
                None
            };
            let codex_changed = observed_codex != codex_stamp;
            if observed == Some(stamp) && !codex_changed && !pending_official {
                return Ok(());
            }
            let mut reconciled = false;
            if codex_changed {
                // Persist passive primary-account switches/adoptions when a
                // stored config already exists; refresh the config stamp afterwards.
                reconciled = blocking(codex_mixin::config::reconcile_stored_codex_primary).await?;
                if reconciled {
                    stamp = async_config_fingerprint().await?;
                }
            }
            let next =
                blocking(move || codex_mixin::application::lifecycle::reload_for_listener(bind))
                    .await?;
            let effective = serving_view(next.clone());
            let catalog_refresh_config =
                (reconciled || (codex_changed && effective != served)).then(|| next.clone());
            if effective != served || pending_official {
                live.apply(next).await?;
                served = effective;
                relays.reconcile(&served, &catalog_tx);
                pending_official = false;
                tracing::info!(%bind, "gateway state reloaded from stored configuration");
            }
            if metadata.is_some()
                && let Some(refresh_config) = catalog_refresh_config
                && let Err(error) = blocking(move || {
                    let codex_config = resolve_codex_config_path(None)?;
                    if !codex_config_is_managed(&codex_config) {
                        return Ok(());
                    }
                    let supported = WebSearchCapabilities::from_default_path(&refresh_config)?
                        .supported_model_ids();
                    let _ = refresh_managed_codex_catalog_with_capabilities(
                        &codex_config,
                        Some(&supported),
                        &refresh_config,
                    )?;
                    Ok(())
                })
                .await
            {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "failed to refresh managed Codex catalog after Codex account change"
                );
            }
            // Record the revision we actually read. A concurrent write gets
            // another pass; a rejected candidate never claims to be applied.
            if let Some((metadata, owner)) = metadata.as_mut() {
                metadata.config_fingerprint = stamp;
                let saved = metadata.clone();
                // An in-flight blocking write can outlive cancellation of this
                // watcher. Retain ownership until the write has actually finished.
                let writer = Arc::clone(owner);
                blocking(move || writer.publish(&saved, None, || {})).await?;
            }
            observed = Some(stamp);
            observed_codex = codex_stamp;
            anyhow::Ok(())
        }
        .await;
        if let Err(error) = applied {
            tracing::warn!(error = %format!("{error:#}"), "could not apply gateway configuration; keeping live state");
        }
    }
}

async fn sync_all_provider_models_once(
    retries: &mut std::collections::HashMap<String, (u32, std::time::Instant)>,
) -> bool {
    let Some(providers) = tokio::task::spawn_blocking(providers_or_log)
        .await
        .ok()
        .flatten()
    else {
        return false;
    };
    let mut changed = false;
    let mut official_catalog_changed = false;
    retries.retain(|id, _| providers.iter().any(|provider| provider.id == *id));
    for provider in providers {
        let id = provider.id.clone();
        let is_agy = provider.is_agy;
        if retries
            .get(&id)
            .is_some_and(|(_, next)| *next > std::time::Instant::now())
        {
            continue;
        }
        match sync_provider_models(provider).await {
            Some(updated) => {
                changed |= updated;
                official_catalog_changed |= updated
                    && id == crate::cli::commands::providers::official_models::OFFICIAL_PROVIDER_ID;
                retries.remove(&id);
            }
            None => {
                let failures = retries
                    .get(&id)
                    .map_or(0, |(failures, _)| *failures)
                    .saturating_add(1);
                let cap = if is_agy {
                    AGY_MODEL_REFRESH_INTERVAL
                } else {
                    PROVIDER_MODEL_REFRESH_BACKOFF_CAP
                };
                let delay = PROVIDER_MODEL_REFRESH_INTERVAL
                    .saturating_mul(1_u32 << failures.min(5))
                    .min(cap);
                tracing::info!(
                    provider_id = %id,
                    failures,
                    retry_in_secs = delay.as_secs(),
                    "provider model refresh backs off after a failure"
                );
                retries.insert(id, (failures, std::time::Instant::now() + delay));
            }
        }
    }
    refresh_client_models_after_change(changed).await;
    official_catalog_changed
}

/// Disabled providers do not take part in scheduled metadata refresh.
fn model_refresh_targets(
    providers: &[codex_mixin::provider::ProviderDefinition],
) -> Vec<ProviderModelRefreshTarget> {
    providers
        .iter()
        .filter(|provider| provider.enabled && !provider.is_remote_mixin())
        .filter(|provider| {
            matches!(provider.preset_id.as_deref(), Some("agy" | "claude-code"))
                || provider.discovered_credential.is_some()
                || !matches!(provider.model_source, ProviderModelSource::Static)
        })
        // A provider's own refresh policy can turn background refresh off or
        // space it out; `provider discover` still refreshes on demand.
        .filter(|provider| {
            let Some(policy) = provider.model_refresh else {
                return true;
            };
            if !policy.enabled {
                return false;
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|time| time.as_millis())
                .unwrap_or_default();
            provider.models_refreshed_at_ms.is_none_or(|last| {
                u128::from(last) > now
                    || now.saturating_sub(u128::from(last))
                        >= u128::from(policy.interval_seconds) * 1_000
            })
        })
        .filter(|provider| {
            if provider.preset_id.as_deref() != Some("agy") {
                return true;
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|time| time.as_millis())
                .unwrap_or_default();
            provider.models_refreshed_at_ms.is_none_or(|last| {
                u128::from(last) > now
                    || now.saturating_sub(u128::from(last))
                        >= AGY_MODEL_REFRESH_INTERVAL.as_millis()
            })
        })
        .map(|provider| ProviderModelRefreshTarget {
            is_agy: provider.preset_id.as_deref() == Some("agy"),
            display_name: if provider.display_name.trim().is_empty() {
                provider.id.clone()
            } else {
                provider.display_name.clone()
            },
            id: provider.id.clone(),
        })
        .collect()
}

async fn refresh_client_models_after_change(changed: bool) {
    if !changed {
        return;
    }
    let codex_managed = blocking(|| {
        Ok(resolve_codex_config_path(None)
            .ok()
            .is_some_and(|path| codex_config_is_managed(&path)))
    })
    .await
    .unwrap_or(false);
    if codex_managed && let Err(error) = crate::cli::refresh_default_managed_codex_catalog().await {
        tracing::warn!(error = %format!("{error:#}"), "automatic Codex catalog refresh failed");
    }
    if let Err(error) = blocking(crate::cli::sync_installed_client_models).await {
        tracing::warn!(error = %format!("{error:#}"), "automatic client model sync failed");
    }
}

/// Saves newly found AGY/Kiro logins. A failure only affects discovery, so it
/// is logged and the gateway keeps starting with the providers it has.
fn adopt_local_logins_or_log() {
    match codex_mixin::application::provider::adopt_local_logins() {
        Ok(ids) if !ids.is_empty() => {
            tracing::info!(providers = ?ids, "adopted local OAuth logins");
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "local OAuth login discovery failed");
        }
    }
}

fn dynamic_providers() -> anyhow::Result<Vec<ProviderModelRefreshTarget>> {
    adopt_local_logins_or_log();
    let mut providers = load_stored_config()?
        .map(|stored| model_refresh_targets(&stored.providers))
        .unwrap_or_default();
    let config = GatewayConfig::from_stored_config()?;
    if codex_mixin::catalog::official_models::default_account_ready(&config) {
        providers.insert(
            0,
            ProviderModelRefreshTarget {
                is_agy: false,
                id: crate::cli::commands::providers::official_models::OFFICIAL_PROVIDER_ID
                    .to_owned(),
                display_name: "OpenAI".to_owned(),
            },
        );
    }
    Ok(providers)
}

async fn sync_provider_models(provider: ProviderModelRefreshTarget) -> Option<bool> {
    let provider_id = provider.id.clone();
    let changes = match crate::cli::commands::providers::discover_models_with_output(
        &provider_id,
        true,
    )
    .await
    {
        Ok(changes) => changes,
        Err(error) => {
            tracing::warn!(
                provider_id,
                error = %format!("{error:#}"),
                "periodic provider model refresh failed"
            );
            return None;
        }
    };
    Some(finish_model_refresh(provider, provider_id, changes).await)
}

async fn finish_model_refresh(
    provider: ProviderModelRefreshTarget,
    provider_id: String,
    changes: codex_mixin::provider::ModelDiscoveryChanges,
) -> bool {
    if changes.added.len() >= codex_mixin::provider::AUTO_SELECT_NEW_MODEL_LIMIT {
        tracing::warn!(
            provider_id,
            added = changes.added.len(),
            "model batch exceeds automatic selection limit"
        );
    }
    if changes.added.is_empty() && changes.removed.is_empty() {
        return !changes.updated.is_empty();
    }
    if provider.is_agy {
        tracing::info!(
            provider_id,
            added = changes.added.len(),
            unavailable = changes.removed.len(),
            "AGY account model directory changed; existing selections were preserved"
        );
    } else {
        notify_model_changes(provider_id, provider.display_name, changes).await;
    }
    true
}

async fn notify_model_changes(
    provider_id: String,
    provider_display_name: String,
    changes: codex_mixin::provider::ModelDiscoveryChanges,
) {
    let Some(notification) = model_notification(&provider_display_name, &changes) else {
        return;
    };
    let delivery = tokio::task::spawn_blocking(move || show_notification(&notification)).await;
    match delivery {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => tracing::warn!(
            provider_id,
            error = %format!("{error:#}"),
            "model change notification failed"
        ),
        Err(error) => {
            tracing::warn!(provider_id, error = %error, "model change notification task failed")
        }
    }
}

fn model_notification(
    provider_display_name: &str,
    changes: &codex_mixin::provider::ModelDiscoveryChanges,
) -> Option<DesktopNotification> {
    let mut lines = Vec::new();
    if !changes.auto_selected.is_empty() {
        lines.push(format!(
            "✓ 新发现 {} 个：{}",
            changes.auto_selected.len(),
            summarize_models(&changes.auto_selected)
        ));
    }
    if !changes.removed.is_empty() {
        lines.push(format!(
            "− 当前目录不可用 {} 个：{}",
            changes.removed.len(),
            summarize_models(&changes.removed)
        ));
    }
    (!lines.is_empty()).then(|| DesktopNotification {
        title: "Codex Mixin".to_owned(),
        subtitle: format!("{provider_display_name} · 模型列表已更新"),
        body: lines.join("\n"),
    })
}

fn summarize_models(models: &[String]) -> String {
    const DISPLAY_LIMIT: usize = 3;
    let mut summary = models
        .iter()
        .take(DISPLAY_LIMIT)
        .cloned()
        .collect::<Vec<_>>()
        .join("、");
    if models.len() > DISPLAY_LIMIT {
        summary.push_str(" 等");
    }
    summary
}

pub(in crate::cli) fn persist_gateway_bind(bind: SocketAddr) -> anyhow::Result<bool> {
    let Some(mut stored) = load_stored_config()? else {
        return Ok(false);
    };
    let bind = bind.to_string();
    if stored.gateway_bind.as_deref() == Some(&bind) {
        return Ok(false);
    }
    stored.gateway_bind = Some(bind);
    save_stored_config(&stored)?;
    Ok(true)
}

pub(in crate::cli) async fn bind_gateway_listener(
    bind: SocketAddr,
    automatic_bind: bool,
) -> anyhow::Result<tokio::net::TcpListener> {
    listener::bind(bind, automatic_bind).await
}

#[allow(clippy::cognitive_complexity)]
pub(in crate::cli) async fn start(
    bind: Option<SocketAddr>,
    daemon: bool,
    log_file: Option<PathBuf>,
) -> anyhow::Result<()> {
    let mut config = GatewayConfig::from_stored_config()?;
    // The daemon supervisor spawns a foreground child. Only the process that
    // actually owns the listener reserves the runtime.
    let runtime_guard = if daemon {
        None
    } else {
        Some(Arc::new(blocking(RuntimeMetadataGuard::acquire).await?))
    };
    let config_path = resolve_codex_config_path(None)?;
    let auxiliary_provider_enabled = config
        .providers
        .iter()
        .any(|provider| provider.enabled && provider.auxiliary_model_upstream);
    if codex_config_is_managed(&config_path)
        && let Err(error) = reconcile_managed_skills(&codex_home_path(), auxiliary_provider_enabled)
    {
        eprintln!(
            "warning: Codex Mixin skill guardian could not reconcile managed skills: {error:#}"
        );
    }
    let automatic_bind = bind.is_none();
    if let Some(bind) = bind {
        config.bind = bind;
    }
    if !config.bind.ip().to_canonical().is_loopback()
        && config.gateway_api_keys.is_empty()
        && let Some(key) = codex_mixin::config::ensure_gateway_api_key()?
    {
        eprintln!(
            "Gateway listens on {}. Loopback and private LAN peers need no key; other peers must send this gateway API key (Authorization: Bearer or x-api-key):\n  {key}\nSaved as gateway_api_key in {}.",
            config.bind,
            codex_mixin::config::stored_config_path().display()
        );
        config.gateway_api_key = Some(key);
    }
    log_gateway_configuration(&config);
    let Some(runtime_guard) = runtime_guard else {
        return start_daemon(bind, log_file, &config, false);
    };
    let listener = bind_gateway_listener(config.bind, automatic_bind).await?;
    let actual_bind = listener.local_addr()?;
    config.bind = actual_bind;
    // Persist explicit binds too, so a wider `--bind` survives service restarts.
    persist_gateway_bind(actual_bind)?;
    if codex_config_is_managed(&config_path)
        && let Err(error) = sync_managed_codex_gateway_base_url(&config_path, actual_bind)
    {
        tracing::error!(
            config_path = %config_path.display(),
            error = %format!("{error:#}"),
            "failed to sync managed Codex gateway base_url; reconnect Codex with codex-mixin connect codex"
        );
    }
    // Service start is an explicit client-integration point: push the current
    // gateway client key into every installed client. A corrupted client must
    // not block the gateway from starting; report it and continue.
    if let Err(error) = crate::cli::sync_installed_client_keys() {
        tracing::error!(
            error = %format!("{error:#}"),
            "failed to sync installed client gateway keys; reconnect affected clients with codex-mixin connect"
        );
    }
    // Client sync can create and persist a missing dedicated key. Build every
    // server state from that committed configuration while preserving the
    // listener's actual address selected above.
    config = codex_mixin::application::lifecycle::reload_for_listener(actual_bind)?;
    let supported_models = WebSearchCapabilities::from_default_path(&config)?.supported_model_ids();
    let stop_provider_model_refresh = Arc::new(AtomicBool::new(false));
    let refresh_stop = Arc::clone(&stop_provider_model_refresh);
    let (reload_sender, reload_receiver) = tokio::sync::watch::channel(0_u64);
    let provider_model_refresh_task = tokio::spawn(async move {
        let mut retries = std::collections::HashMap::new();
        if sync_all_provider_models_once(&mut retries).await {
            reload_sender.send_modify(|revision| *revision = (*revision).wrapping_add(1));
        }
        let mut interval = tokio::time::interval(PROVIDER_MODEL_REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        while !refresh_stop.load(Ordering::Acquire) {
            interval.tick().await;
            if refresh_stop.load(Ordering::Acquire) {
                break;
            }
            if sync_all_provider_models_once(&mut retries).await {
                reload_sender.send_modify(|revision| *revision = (*revision).wrapping_add(1));
            }
        }
    });
    let capabilities_config_path = config_path.clone();
    let refresh_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(CODEX_CATALOG_REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        let mut last_stamp: Option<CatalogRefreshStamp> = None;
        loop {
            interval.tick().await;
            // Nothing the refresh reads has changed since the last pass, so
            // skip the managed check, config read, and catalog re-parse
            // entirely; only a handful of metadata stats run.
            let stamp = catalog_refresh_stamp(&capabilities_config_path).await;
            if stamp.is_some() && stamp == last_stamp {
                continue;
            }
            if !codex_config_is_managed(&capabilities_config_path) {
                last_stamp = stamp;
                continue;
            }
            log_codex_catalog_refresh_started(
                &capabilities_config_path,
                "periodic",
                "capability_cache",
            );
            let catalog_path = capabilities_config_path.clone();
            let refresh_result = tokio::task::spawn_blocking(move || {
                let current = GatewayConfig::from_stored_config()?;
                let capabilities = WebSearchCapabilities::from_default_path(&current)?;
                refresh_managed_codex_catalog_with_capabilities(
                    &catalog_path,
                    Some(&capabilities.supported_model_ids()),
                    &current,
                )
            })
            .await
            .context("join periodic Codex catalog refresh")
            .and_then(|result| result);
            match refresh_result {
                Ok(changed) => {
                    // Only a completed refresh proves the inputs are consumed;
                    // a failure retries on the next tick.
                    last_stamp = stamp;
                    log_codex_catalog_refresh(
                        &capabilities_config_path,
                        "periodic",
                        "capability_cache",
                        changed,
                    );
                }
                Err(err) => tracing::warn!(
                    trigger = "periodic",
                    source = "capability_cache",
                    error = %format!("{err:#}"),
                    "failed to refresh Codex model catalog"
                ),
            }
        }
    });
    let startup_config = Arc::new(config.clone());
    let official_refresh_config = Arc::clone(&startup_config);
    let official_refresh_config_path = config_path.clone();
    let official_refresh_task = tokio::spawn(async move {
        refresh_official_codex_catalog(
            &official_refresh_config_path,
            &official_refresh_config,
            "gateway_start",
        )
        .await;
        let mut interval = tokio::time::interval(OFFICIAL_CODEX_CATALOG_REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        loop {
            interval.tick().await;
            refresh_official_codex_catalog(
                &official_refresh_config_path,
                &official_refresh_config,
                "periodic",
            )
            .await;
        }
    });
    let pid = std::process::id();
    let runtime = RuntimeMetadata {
        pid,
        bind: actual_bind,
        started_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        config_fingerprint: config_fingerprint()?,
    };
    let daemon_log = log_file
        .clone()
        .filter(|_| std::env::var_os(daemon::DAEMON_CHILD_ENV).is_some_and(|value| value == "1"));
    let writer = Arc::clone(&runtime_guard);
    let runtime = blocking(move || {
        writer.publish(&runtime, daemon_log, || {
            remember_log_file(log_file.as_deref());
            record_gateway_run_started();
        })?;
        Ok(runtime)
    })
    .await?;
    let startup_config_path = config_path.clone();
    // Catalog sync reads configuration repeatedly. On Windows each protected
    // read can launch an ACL process; keep this off the readiness path.
    let startup_catalog_task = tokio::task::spawn_blocking(move || {
        if codex_config_is_managed(&startup_config_path) {
            log_codex_catalog_refresh_started(
                &startup_config_path,
                "gateway_start",
                "capability_cache",
            );
            match refresh_managed_codex_catalog_with_capabilities(
                &startup_config_path,
                Some(&supported_models),
                &startup_config,
            ) {
                Ok(changed) => log_codex_catalog_refresh(
                    &startup_config_path,
                    "gateway_start",
                    "capability_cache",
                    changed,
                ),
                Err(err) => tracing::warn!(
                    trigger = "gateway_start",
                    source = "capability_cache",
                    error = %format!("{err:#}"),
                    "failed to refresh Codex model catalog"
                ),
            }
        }
        match crate::cli::sync_installed_client_models() {
            Ok(refreshed) if !refreshed.is_empty() => tracing::info!(
                clients = refreshed.join(", "),
                "refreshed connected client model catalogs"
            ),
            Ok(_) => {}
            Err(err) => tracing::warn!(
                error = %format!("{err:#}"),
                "failed to refresh connected client model catalogs"
            ),
        }
        // Updates can add reporting hooks. Installing them here reaches users
        // who upgrade without changing a provider.
        if let Err(err) = crate::cli::commands::report_hook::sync_installation() {
            tracing::warn!(
                error = %format!("{err:#}"),
                "failed to synchronize reporting hooks"
            );
        }
    });
    let startup_catalog_task = tokio::spawn(async move {
        if let Err(error) = startup_catalog_task.await {
            tracing::error!(error = %error, "startup model catalog task failed");
        }
    });
    let owner = Arc::clone(&runtime_guard);
    let result = serve_with_remote(
        config.clone(),
        listener,
        codex_mixin::server::RemoteApi::Shared(
            codex_mixin::application::provider::quota::published,
        ),
        async move |live| {
            watch_runtime_config(live, config, Some((runtime, owner)), reload_receiver).await
        },
    )
    .await
    .map(|_| ());
    refresh_task.abort();
    official_refresh_task.abort();
    startup_catalog_task.abort();
    provider_model_refresh_task.abort();
    stop_provider_model_refresh.store(true, Ordering::Release);
    match &result {
        Ok(()) => tracing::info!(pid, "gateway stopped"),
        Err(error) => tracing::error!(
            pid,
            error = %format!("{error:#}"),
            "gateway stopped with error"
        ),
    }
    result
}

fn codex_config_is_managed(config_path: &Path) -> bool {
    match codex_mixin::clients::codex::is_managed(config_path) {
        Ok(managed) => managed,
        Err(error) => {
            tracing::error!(
                config_path = %config_path.display(),
                error = %format!("{error:#}"),
                "failed to inspect Codex configuration; skipping Codex sync"
            );
            false
        }
    }
}

async fn refresh_official_codex_catalog(
    config_path: &Path,
    config: &GatewayConfig,
    trigger: &'static str,
) {
    if !codex_config_is_managed(config_path) {
        return;
    }
    log_codex_catalog_refresh_started(config_path, trigger, "official_remote");
    let supported_models = match WebSearchCapabilities::from_default_path(config) {
        Ok(capabilities) => Some(capabilities.supported_model_ids()),
        Err(err) => {
            tracing::warn!(
                error = %format!("{err:#}"),
                "failed to load web search capabilities"
            );
            None
        }
    };
    match refresh_managed_official_codex_catalog(config_path, supported_models.as_ref()).await {
        Ok(changed) => log_codex_catalog_refresh(config_path, trigger, "official_remote", changed),
        Err(err) => tracing::warn!(
            trigger,
            source = "official_remote",
            error = %format!("{err:#}"),
            "failed to refresh official Codex model catalog"
        ),
    }
}

fn log_codex_catalog_refresh_started(config_path: &Path, trigger: &str, source: &str) {
    tracing::info!(
        trigger,
        source,
        config_path = %config_path.display(),
        "Codex model catalog refresh started"
    );
}

fn log_codex_catalog_refresh(config_path: &Path, trigger: &str, source: &str, changed: bool) {
    match managed_catalog_summary(config_path) {
        Ok(Some(summary)) => tracing::info!(
            trigger,
            source,
            changed,
            catalog_path = %summary.catalog_path.display(),
            mode = summary.mode,
            model_count = summary.model_count,
            managed_model_count = summary.managed_model_count,
            "Codex model catalog refresh completed"
        ),
        Ok(None) => tracing::info!(
            trigger,
            source,
            changed,
            config_path = %config_path.display(),
            "Codex model catalog refresh skipped; config is not managed"
        ),
        Err(error) => tracing::warn!(
            trigger,
            source,
            changed,
            config_path = %config_path.display(),
            error = %format!("{error:#}"),
            "Codex model catalog refreshed but summary could not be read"
        ),
    }
}
fn providers_or_log() -> Option<Vec<ProviderModelRefreshTarget>> {
    match dynamic_providers() {
        Ok(providers) => Some(providers),
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "failed to load providers for model sync");
            None
        }
    }
}
