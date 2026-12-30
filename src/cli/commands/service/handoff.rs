//! Private, configuration-scoped upgrade admission and recovery. The running
//! listener holds a shared lease for every accepted turn; only an exclusive
//! lease permits retiring that exact generation.
use super::*;
use crate::cli::runtime::runtime_metadata_path;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Seek as _, SeekFrom, Write as _};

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
        tmp.write_all(b"+")?;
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
    Ok((observed.strip_prefix('+') == Some(nonce.as_str())).then_some(file))
}

// The server reads its own generation receipt. No external "stop this global
// service" command survives its coordinator or can hit a later PID/job.
fn retired(runtime: &RuntimeMetadata) -> bool {
    runtime.update_nonce.as_ref().is_some_and(|nonce| {
        fs::read_to_string(lease_path(runtime.pid))
            .ok()
            .is_some_and(|state| state.strip_prefix('!') == Some(nonce.as_str()))
    })
}

pub(super) async fn wait_for_retirement(runtime: &RuntimeMetadata) {
    if runtime.update_nonce.is_none() {
        return std::future::pending().await;
    }
    loop {
        tokio::time::sleep(RUNTIME_CONFIG_WATCH_INTERVAL).await;
        if retired(runtime) {
            return;
        }
    }
}

const RECOVERY: &str = "CODEX_MIXIN_INTERNAL_UPDATE_RECOVERY";
fn standby() -> anyhow::Result<()> {
    if std::env::var_os(RECOVERY).is_none() {
        // A fixed sibling can finish the recorded transaction even if the GUI
        // and its initial command both exit. It never initiates an update.
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        cmd.args(["--no-tui", "service", "ensure", "--if-idle", "--json"])
            .env(RECOVERY, "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        codex_mixin::platform::prepare_daemon_command(&mut cmd)?;
        cmd.spawn()?;
    }
    Ok(())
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
    pid: u32,
    started_at: u64,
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
    async fn finish(
        self,
        command: &ServiceCommandLine,
        config: &GatewayConfig,
    ) -> anyhow::Result<()> {
        // Allow the old listener one watcher tick and its full, bounded HTTP
        // drain (idle connections may still be open after all turns finished).
        let timeout = tokio::time::Instant::now() + Duration::from_secs(15);
        while tokio::time::Instant::now() < timeout {
            let current = gateway_snapshot(config).await?;
            if let Some(r) = &current.records.runtime
                && (r.pid != self.pid
                    || r.started_at != self.started_at
                    || r.update_nonce.as_ref() != Some(&self.owner))
            {
                // A new owner is never an upgrade or cleanup target.
                return cancel();
            }
            if !current.process_alive() && !current.healthy() {
                let pid = self.pid;
                let born = self.started_at;
                let nonce = self.owner.clone();
                if blocking(move || crate::cli::runtime::vacated_update(pid, born, &nonce)).await? {
                    let vacant = gateway_snapshot(config).await?;
                    if !vacant.process_alive()
                        && !vacant.healthy()
                        && vacant.records.runtime.is_none()
                        && vacant.records.daemon.is_none()
                    {
                        return self.start(command, config).await;
                    }
                    return cancel();
                }
            }
            tokio::time::sleep(GATEWAY_STOP_DELAY).await;
        }
        anyhow::bail!("waiting for the retiring gateway; the update will retry")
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
    let pending = Intent::read()?;
    if pending.is_none() && std::env::var_os(RECOVERY).is_some() {
        return Ok(());
    }
    if let Some(intent) = pending {
        if intent.config != command.config_path || intent.version != target {
            cancel()?;
            return Ok(());
        }
        if !snap.process_alive()
            || snap
                .records
                .runtime
                .as_ref()
                .is_none_or(|r| r.update_nonce.as_ref() != Some(&intent.owner) || retired(r))
        {
            return intent.finish(&command, &config).await;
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
    let Some(mut admission) = acquire(runtime)? else {
        return Ok(());
    };
    snap.records.ensure_current()?;
    let intent = Intent {
        config: command.config_path.clone(),
        version: target.into(),
        owner,
        pid: runtime.pid,
        started_at: runtime.started_at,
        backend,
    };
    intent.write()?;
    standby()?;
    admission.seek(SeekFrom::Start(0))?;
    admission.write_all(b"!")?;
    admission.sync_data()?;
    drop(admission);
    intent.finish(&command, &config).await
}
