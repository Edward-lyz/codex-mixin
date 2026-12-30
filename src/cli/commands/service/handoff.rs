//! Restart the managed gateway once after a desktop update. The receipt only
//! preserves the selected address/backend if the start fails or the app exits.
use super::*;
use crate::cli::runtime::runtime_metadata_path;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};

fn intent_file() -> PathBuf {
    runtime_metadata_path().with_added_extension("update-intent")
}

pub(in crate::cli) fn pending_endpoint() -> Option<SocketAddr> {
    let intent = Intent::read().ok()??;
    intent.applies().ok()?.then_some(intent.endpoint)
}

// A replacement child of the original backend must bind the exact old
// endpoint. Normal foreground launches and intentional restarts are unchanged.
pub(super) fn restoring_endpoint(saved: SocketAddr) -> anyhow::Result<Option<SocketAddr>> {
    let daemon = std::env::var_os(daemon::DAEMON_CHILD_ENV).is_some_and(|v| v == "1");
    let supervised = std::env::var_os("CODEX_MIXIN_SUPERVISED_GATEWAY").is_some_and(|v| v == "1");
    if !(daemon || supervised) {
        return Ok(None);
    }
    let Some(intent) = Intent::read()? else {
        return Ok(None);
    };
    if !intent.applies()?
        || !match intent.backend {
            Backend::Daemon { .. } => daemon,
            Backend::Startup => supervised,
        }
    {
        return Ok(None);
    }
    check_saved(intent.endpoint, saved)?;
    Ok(Some(intent.endpoint))
}

// Explicit stop/start and update coordination use one profile-scoped lock.
// An explicit stop cancels recovery even if the replacement start failed.
pub(super) fn controller() -> anyhow::Result<File> {
    let path = runtime_metadata_path().with_added_extension("update-control");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    lock.lock()?;
    Ok(lock)
}

pub(super) fn cancel() -> anyhow::Result<()> {
    match fs::remove_file(intent_file()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

// Explicit daemon-only start/restart historically competes for listener
// ownership without a control lock. Only serialize when cancelling a pending
// automatic update; the existing lifetime locks protect ordinary successors.
pub(super) fn cancel_if_pending() -> anyhow::Result<Option<File>> {
    if !intent_file().try_exists()? {
        return Ok(None);
    }
    let lock = controller()?;
    cancel()?;
    Ok(Some(lock))
}

pub(super) fn check_saved(endpoint: SocketAddr, saved: SocketAddr) -> anyhow::Result<()> {
    anyhow::ensure!(
        saved == endpoint,
        "Saved gateway address changed from {} to {saved}; the update is pending. Restore the original address or explicitly restart the gateway to apply the saved address.",
        endpoint
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
enum Backend {
    Daemon { log: PathBuf },
    Startup,
}

#[derive(Serialize, Deserialize)]
struct Intent {
    config: PathBuf,
    version: String,
    pid: u32,
    started_at: u64,
    endpoint: SocketAddr,
    backend: Backend,
}

impl Intent {
    fn applies(&self) -> anyhow::Result<bool> {
        Ok(
            self.config == std::path::absolute(codex_mixin::config::stored_config_path())?
                && semver::Version::parse(&self.version)
                    .ok()
                    .is_some_and(|old| {
                        !old.cmp_precedence(
                            &semver::Version::parse(env!("CARGO_PKG_VERSION"))
                                .expect("Cargo package version"),
                        )
                        .is_gt()
                    }),
        )
    }

    fn read() -> anyhow::Result<Option<Self>> {
        match fs::read(intent_file()) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn write(&self) -> anyhow::Result<()> {
        codex_mixin::platform::write_atomic_if_changed(&intent_file(), &serde_json::to_vec(self)?)?;
        Ok(())
    }

    fn previous(&self, runtime: &RuntimeMetadata) -> bool {
        (runtime.pid, runtime.started_at, runtime.bind)
            == (self.pid, self.started_at, self.endpoint)
    }

    async fn finish(self, command: &ServiceCommandLine) -> anyhow::Result<()> {
        check_saved(self.endpoint, GatewayConfig::from_stored_config()?.bind)?;
        let mut stop_sent = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let snap = gateway_snapshot_at(self.endpoint).await?;
            if let Some(runtime) = snap.records.runtime.as_ref()
                && !self.previous(runtime)
            {
                // Another owner already took over. Never restart a successor.
                if runtime.bind != self.endpoint
                    || runtime.version.as_deref() != Some(self.version.as_str())
                {
                    cancel()?;
                    anyhow::bail!(
                        "Gateway ownership changed during the update; the new owner was left untouched."
                    );
                }
                if snap.healthy() {
                    cancel()?;
                    return Ok(());
                }
                anyhow::ensure!(
                    tokio::time::Instant::now() < deadline,
                    "The replacement has not become healthy; its update will retry."
                );
                tokio::time::sleep(GATEWAY_STOP_DELAY).await;
                continue;
            }

            if snap.process_alive() && !stop_sent {
                let Some(runtime) = snap.records.runtime.as_ref() else {
                    anyhow::bail!("The previous gateway's ownership could not be verified.");
                };
                anyhow::ensure!(
                    self.previous(runtime),
                    "Gateway ownership changed during update"
                );
                self.stop(command, snap.records).await?;
                stop_sent = true;
                continue;
            }

            if !snap.process_alive() && !snap.healthy() {
                let (pid, born, bind) = (self.pid, self.started_at, self.endpoint);
                if blocking(move || crate::cli::runtime::vacated_update(pid, born, bind)).await? {
                    return self.start(command).await;
                }
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "The previous gateway has not stopped; its update will retry."
            );
            tokio::time::sleep(GATEWAY_STOP_DELAY).await;
        }
    }

    async fn stop(
        &self,
        command: &ServiceCommandLine,
        records: GatewayRecords,
    ) -> anyhow::Result<()> {
        let command = command.clone();
        let pid = self.pid;
        let endpoint = self.endpoint;
        let daemon = matches!(self.backend, Backend::Daemon { .. });
        blocking(move || {
            check_saved(endpoint, GatewayConfig::from_stored_config()?.bind)?;
            records.ensure_current()?;
            if daemon {
                anyhow::ensure!(
                    records.has_managed_listener(pid)?,
                    "The daemon owner changed"
                );
            } else {
                anyhow::ensure!(
                    codex_mixin::platform::startup_service_matches_gateway(
                        &command.spec(),
                        Some(pid)
                    )?,
                    "The startup service no longer owns the previous gateway."
                );
                records.ensure_current()?;
                stop_startup_service()?;
                // A service manager may already have removed the recorded
                // listener, or may stop its wrapper before the listener exits.
                // Only the still-current, previously proven owner may be stopped.
                if !pid_is_running(pid)? || records.ensure_current().is_err() {
                    return Ok(());
                }
            }
            daemon::stop_with_output(records, false, true)
        })
        .await
    }

    async fn start(self, command: &ServiceCommandLine) -> anyhow::Result<()> {
        check_saved(self.endpoint, GatewayConfig::from_stored_config()?.bind)?;
        // Do not start on top of a foreign listener or a just-published owner.
        let vacant = gateway_snapshot_at(self.endpoint).await?;
        anyhow::ensure!(
            !vacant.process_alive()
                && !vacant.healthy()
                && vacant.records.runtime.is_none()
                && vacant.records.daemon.is_none(),
            "Another gateway appeared while updating; it was left untouched."
        );
        match self.backend {
            Backend::Daemon { log } => {
                blocking(move || daemon::spawn_daemon(None, log, true)).await?
            }
            Backend::Startup => {
                let command = command.clone();
                blocking(move || {
                    anyhow::ensure!(
                        codex_mixin::platform::startup_service_matches_gateway(&command.spec(), None)?,
                        "The startup service no longer belongs to this gateway; its update is pending."
                    );
                    let service = startup_service_status(&command.spec())?;
                    anyhow::ensure!(!service.loaded, "The startup service is already running.");
                    if !service.current {
                        install_startup_service(&command.spec())?;
                    }
                    start_startup_service()
                }).await?;
            }
        }
        wait_for_gateway_replacement(self.endpoint, Some((self.pid, self.started_at))).await?;
        cancel()
    }
}

pub(super) async fn run() -> anyhow::Result<()> {
    let _control = management_locks().await?;
    let config = GatewayConfig::from_stored_config()?;
    let command = ServiceCommandLine::current()?;
    let target = env!("CARGO_PKG_VERSION");

    if let Some(mut intent) = Intent::read()? {
        if intent.applies()? {
            if intent.version != target {
                intent.version = target.into();
                intent.write()?;
            }
            return intent.finish(&command).await;
        }
        cancel()?;
    }

    let snap = gateway_snapshot(&config).await?;
    let Some(runtime) = snap.records.runtime.as_ref() else {
        return Ok(());
    };
    if !snap.process_alive()
        || config.bind != snap.bind
        || !snap
            .running_version
            .as_deref()
            .and_then(|v| semver::Version::parse(v).ok())
            .is_some_and(|old| {
                old.cmp_precedence(&semver::Version::parse(target).expect("Cargo package version"))
                    .is_lt()
            })
    {
        return Ok(());
    }

    let backend = if let Some(daemon) = &snap.records.daemon {
        if !daemon.log_file.is_absolute() || !snap.records.has_managed_listener(daemon.pid)? {
            return Ok(());
        }
        Backend::Daemon {
            log: daemon.log_file.clone(),
        }
    } else {
        let command = command.clone();
        let pid = runtime.pid;
        if !blocking(move || {
            codex_mixin::platform::startup_service_matches_gateway(&command.spec(), Some(pid))
        })
        .await?
        {
            return Ok(());
        }
        Backend::Startup
    };
    snap.records.ensure_current()?;
    if GatewayConfig::from_stored_config()?.bind != snap.bind {
        return Ok(());
    }
    let intent = Intent {
        config: command.config_path.clone(),
        version: target.into(),
        pid: runtime.pid,
        started_at: runtime.started_at,
        endpoint: snap.bind,
        backend,
    };
    intent.write()?;
    intent.finish(&command).await
}
