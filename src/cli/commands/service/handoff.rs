//! Private, configuration-scoped upgrade admission and recovery. The running
//! listener holds a shared lease for every accepted turn; only an exclusive
//! lease permits retiring that exact generation.
use super::*;
use crate::cli::runtime::runtime_metadata_path;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Write as _};

fn lease_path(pid: u32) -> PathBuf {
    codex_mixin::config::stored_config_path().with_added_extension(format!("admission-{pid}"))
}

pub(super) struct PublishedLease {
    path: PathBuf,
    pub nonce: String,
}
impl PublishedLease {
    pub fn create(pid: u32) -> anyhow::Result<Self> {
        let path = lease_path(pid);
        let mut tmp =
            tempfile::NamedTempFile::new_in(path.parent().context("admission directory")?)?;
        let nonce = uuid::Uuid::new_v4().to_string();
        tmp.write_all(nonce.as_bytes())?;
        tmp.persist(&path)?;
        Ok(Self { path, nonce })
    }
}
impl Drop for PublishedLease {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire(runtime: &RuntimeMetadata) -> anyhow::Result<Option<File>> {
    let Some(nonce) = &runtime.update_nonce else {
        return Ok(None);
    };
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(lease_path(runtime.pid))?;
    let mut observed = String::new();
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    match file.try_lock() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    Read::by_ref(&mut file)
        .take(64)
        .read_to_string(&mut observed)?;
    Ok((observed == *nonce).then_some(file))
}

fn intent_file() -> PathBuf {
    runtime_metadata_path().with_added_extension("update-intent")
}
pub(in crate::cli) fn pending() -> bool {
    intent_file().is_file()
}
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

#[derive(Serialize, Deserialize)]
enum Backend {
    Daemon {
        bind: Option<SocketAddr>,
        log: PathBuf,
    },
    Startup,
}
#[derive(Serialize, Deserialize)]
struct Intent {
    config: PathBuf,
    version: String,
    owner: String,
    backend: Backend,
}
impl Intent {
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
    async fn start(
        self,
        command: &ServiceCommandLine,
        config: &GatewayConfig,
    ) -> anyhow::Result<()> {
        match self.backend {
            Backend::Daemon { bind, log } => {
                blocking(move || daemon::spawn_daemon(bind, log, true)).await?
            }
            Backend::Startup => {
                // Never start a newly registered job for a different profile.
                if !command.status().await?.current {
                    return cancel();
                }
                blocking(start_startup_service).await?;
            }
        }
        wait_for_gateway_ready(config).await?;
        cancel()
    }
}

pub(super) async fn run() -> anyhow::Result<()> {
    let _control = blocking(controller).await?;
    let config = GatewayConfig::from_stored_config()?;
    let command = ServiceCommandLine::current()?;
    let snap = gateway_snapshot(&config).await?;
    let target = env!("CARGO_PKG_VERSION");
    if let Some(intent) = Intent::read()? {
        if intent.config != command.config_path || intent.version != target {
            cancel()?;
        } else if !snap.process_alive()
            && !snap.healthy()
            && snap.records.runtime.is_none()
            && snap.records.daemon.is_none()
        {
            return intent.start(&command, &config).await;
        } else if snap
            .records
            .runtime
            .as_ref()
            .and_then(|r| r.update_nonce.as_ref())
            != Some(&intent.owner)
        {
            cancel()?;
        }
    }
    let Some(runtime) = snap.records.runtime.as_ref() else {
        return Ok(());
    };
    if !snap.healthy()
        || snap.activity["handoff_ready"] != true
        || snap.activity["active_requests"] != 0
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
    let Some(owner) = runtime.update_nonce.clone() else {
        return Ok(());
    };
    let backend = if let Some(daemon) = &snap.records.daemon {
        if !daemon.log_file.is_absolute() || !snap.records.has_managed_listener(daemon.pid)? {
            return Ok(());
        }
        Backend::Daemon {
            bind: (config.bind != snap.bind || !listener::automatic_port(snap.bind.port()))
                .then_some(snap.bind),
            log: daemon.log_file.clone(),
        }
    } else if runtime.supervised {
        let service = command.status().await?;
        // "Loaded" alone may identify a different configuration of the same OS user.
        if !(service.current && service.installed && service.loaded) {
            return Ok(());
        }
        Backend::Startup
    } else {
        return Ok(());
    };
    let Some(_admission) = acquire(runtime)? else {
        return Ok(());
    };
    snap.records.ensure_current()?;
    let intent = Intent {
        config: command.config_path.clone(),
        version: target.into(),
        owner,
        backend,
    };
    intent.write()?;
    match intent.backend {
        Backend::Daemon { .. } => {
            blocking(move || daemon::stop_update_owner(&snap.records)).await?
        }
        Backend::Startup => {
            blocking(move || {
                snap.records.ensure_current()?;
                stop_startup_service()
            })
            .await?;
            wait_for_gateway_stopped().await?;
        }
    }
    intent.start(&command, &config).await
}
