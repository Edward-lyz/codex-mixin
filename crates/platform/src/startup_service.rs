//! Per-user OS startup service for the gateway.
//!
//! A service definition exists exactly when the user enabled gateway startup
//! at login: launchd LaunchAgent on macOS, an enabled systemd user unit on
//! Linux, and a current-user logon task on Windows. Starting or stopping the
//! gateway never adds or removes the definition, so the user's autostart
//! choice survives restarts, upgrades, and definition migrations.
//!
//! Service identity is global to the OS user. An isolated instance (tests,
//! sandboxes) sets `CODEX_GATEWAY_SERVICE_ID` so its launchd label, systemd
//! unit and Windows task differ from the real ones and can never stop, start
//! or remove the user's real gateway. Unset keeps the default identity.
//!
//! All functions block on OS tools; async callers must use `spawn_blocking`.

// Each adapter uses its own subset; every renderer is tested on every host.
#[allow(dead_code)]
mod definition;

pub use definition::StartupServiceSpec;

#[cfg(target_os = "macos")]
#[path = "startup_service/macos.rs"]
mod implementation;
#[cfg(target_os = "linux")]
#[path = "startup_service/linux.rs"]
mod implementation;
#[cfg(windows)]
#[path = "startup_service/windows.rs"]
mod implementation;
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
#[path = "startup_service/unsupported.rs"]
mod implementation;

/// Observed state of the gateway startup service.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StartupServiceStatus {
    /// A definition is installed, i.e. gateway autostart is enabled.
    pub installed: bool,
    /// The installed definition matches what this executable would install.
    pub current: bool,
    /// The service manager currently owns a loaded or running gateway job.
    pub loaded: bool,
}

/// Whether this platform's service manager supervises the gateway process
/// and can start it on demand.
pub fn startup_service_supported() -> bool {
    implementation::SUPPORTED
}

pub fn startup_service_status(
    spec: &StartupServiceSpec<'_>,
) -> anyhow::Result<StartupServiceStatus> {
    implementation::status(spec)
}

/// Verify the registered startup job belongs to this configuration and, when
/// supplied, is supervising this exact live gateway PID. Older generated
/// definitions are recognized for desktop version replacement.
pub fn startup_service_matches_gateway(
    spec: &StartupServiceSpec<'_>,
    pid: Option<u32>,
) -> anyhow::Result<bool> {
    implementation::matches_gateway(spec, pid)
}

/// Lock the native, per-user service identity across configurations and
/// processes. Keep this guard around the entire observed stop/install/start
/// transaction, not just individual commands: the job name can be reassigned.
pub fn lock_startup_service() -> anyhow::Result<std::fs::File> {
    use std::fs::OpenOptions;
    let id = definition::service_id()?;
    let id = id.map(|id| {
        if cfg!(windows) {
            id.to_ascii_lowercase()
        } else {
            id
        }
    });
    let name = id.map_or_else(
        || "default.lock".to_owned(),
        |id| format!("service-{id}.lock"),
    );
    let dir = startup_lock_directory()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(name))?;
    crate::lock_exclusive(&lock)?;
    Ok(lock)
}

#[cfg(unix)]
fn startup_lock_directory() -> anyhow::Result<std::path::PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let uid = rustix::process::geteuid().as_raw();
    // Unlike HOME, TMPDIR or the selected config path, /tmp is shared by the
    // OS user's native service controls. A private, owner-verified directory
    // prevents another user supplying or replacing this stable lock file.
    let dir = std::path::PathBuf::from(format!("/tmp/.codex-mixin-startup-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    anyhow::ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "startup service lock directory is not private to the current user"
    );
    Ok(dir)
}

#[cfg(windows)]
fn startup_lock_directory() -> anyhow::Result<std::path::PathBuf> {
    use anyhow::Context;
    // Use the OS user's known Local AppData, not a Mixin profile override.
    let local = windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders")
        .ok()
        .and_then(|key| key.get_string("Local AppData").ok())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from))
        .context("resolve the startup service lock directory")?;
    anyhow::ensure!(local.is_absolute(), "Local AppData is not an absolute path");
    let dir = local.join("Codex Mixin/startup-locks");
    std::fs::create_dir_all(&dir)?;
    crate::restrict_owner_only_dir(&dir)?;
    Ok(dir)
}

#[cfg(not(any(unix, windows)))]
fn startup_lock_directory() -> anyhow::Result<std::path::PathBuf> {
    let dir = crate::home_dir_required()?.join(".codex-mixin/startup-locks");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Write or replace the definition and register it for startup at login.
/// Does not start the gateway.
pub fn install_startup_service(spec: &StartupServiceSpec<'_>) -> anyhow::Result<()> {
    implementation::install(spec)
}

/// Start the gateway through the installed service definition.
pub fn start_startup_service() -> anyhow::Result<()> {
    implementation::start()
}

/// Stop a gateway owned by the service manager, keeping the definition.
pub fn stop_startup_service() -> anyhow::Result<()> {
    implementation::stop()
}

/// Stop the managed job and delete the definition.
pub fn remove_startup_service() -> anyhow::Result<()> {
    implementation::remove()
}
