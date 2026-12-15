use std::path::PathBuf;
use std::sync::RwLock;

// Load once at CLI bootstrap, before starting any clients or logging. A
// relocation refreshes this process after publishing the new location.
static SAVED_MIXIN_HOME: RwLock<Option<PathBuf>> = RwLock::new(None);

pub fn mixin_location_file() -> anyhow::Result<PathBuf> {
    Ok(framework_app_root()?.join("codex-mixin/state-home.json"))
}

pub fn default_mixin_home() -> PathBuf {
    home_dir().join(".codex-mixin")
}

pub fn mixin_config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("CODEX_GATEWAY_CONFIG").filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    std::env::var_os("CODEX_MIXIN_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            SAVED_MIXIN_HOME
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
        .unwrap_or_else(default_mixin_home)
        .join("config.json")
}

/// Only inspection and explicit recovery may resolve an offline location.
/// Ordinary commands must not initialize a new tree on a missing mount.
pub fn load_mixin_location(allow_offline: bool) -> anyhow::Result<()> {
    use anyhow::Context;
    if let Some(config) = std::env::var_os("CODEX_GATEWAY_CONFIG").filter(|p| !p.is_empty()) {
        if let Some(location) = std::env::var_os("CODEX_MIXIN_SERVICE_LOCATION") {
            let root: PathBuf = serde_json::from_slice(
                &std::fs::read(location)
                    .context("cannot read the gateway service location; refresh the login task")?,
            )?;
            anyhow::ensure!(
                root.is_absolute()
                    && root.join("config.json") == config
                    && root.join(".mixin-state").is_file(),
                "saved gateway volume is offline or the login task is stale"
            );
        }
        return Ok(());
    }
    if let Some(home) = std::env::var_os("CODEX_MIXIN_HOME").filter(|p| !p.is_empty()) {
        anyhow::ensure!(
            PathBuf::from(home).is_absolute(),
            "CODEX_MIXIN_HOME must be absolute"
        );
        return Ok(());
    }
    let location = mixin_location_file()?;
    let saved = match std::fs::read(&location) {
        Ok(bytes) => {
            let root: PathBuf = serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid state location: {}", location.display()))?;
            anyhow::ensure!(root.is_absolute(), "saved state directory must be absolute");
            anyhow::ensure!(
                allow_offline || root.join(".mixin-state").is_file(),
                "Mixin state folder is unavailable: {}; reconnect it or use `config relocate --reset` to use the default recovery copy (location: {})",
                root.display(),
                location.display()
            );
            Some(root)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("read {}", location.display())),
    };
    *SAVED_MIXIN_HOME
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = saved;
    Ok(())
}

fn home_variables() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("USERPROFILE", "HOME")
    } else {
        ("HOME", "USERPROFILE")
    }
}

pub fn home_dir() -> PathBuf {
    home_dir_required().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn home_dir_required() -> anyhow::Result<PathBuf> {
    let (primary, secondary) = home_variables();
    std::env::var_os(primary)
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os(secondary).filter(|value| !value.is_empty()))
        .map(PathBuf::from)
        .ok_or_else(|| {
            anyhow::anyhow!("home directory is not set (neither {primary} nor {secondary})")
        })
}

/// DSH configuration root, honoring `DSH_HOME` the same way DSH does.
pub fn dsh_home() -> PathBuf {
    std::env::var_os("DSH_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".dsh"))
}

/// Grok Build configuration root, honoring `GROK_HOME` the same way Grok does.
pub fn grok_home() -> PathBuf {
    std::env::var_os("GROK_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".grok"))
}

/// Environment variables through which programs find the user's home. Set
/// all of them on a child so tools that read either one agree.
pub(super) const HOME_VARIABLES: [&str; 2] = ["HOME", "USERPROFILE"];

/// Point a child process at an isolated home directory.
pub fn set_home_env(command: &mut std::process::Command, home: &std::path::Path) {
    for variable in HOME_VARIABLES {
        command.env(variable, home);
    }
}

/// Tokio counterpart of [`set_home_env`].
pub fn set_tokio_home_env(command: &mut tokio::process::Command, home: &std::path::Path) {
    for variable in HOME_VARIABLES {
        command.env(variable, home);
    }
}

/// Name of the running operating system for diagnostics and reports.
pub fn os_name() -> &'static str {
    std::env::consts::OS
}

pub fn claude_desktop_config_root() -> anyhow::Result<PathBuf> {
    let home = home_dir_required()?;
    if cfg!(target_os = "macos") {
        return Ok(home.join("Library/Application Support"));
    }
    if cfg!(windows) {
        return Ok(std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Local")));
    }
    if cfg!(target_os = "linux") {
        let root = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        anyhow::ensure!(root.is_absolute(), "XDG_CONFIG_HOME must be absolute");
        return Ok(root);
    }
    anyhow::bail!("Claude Desktop integration is unsupported on this platform")
}

// Framework configuration locations follow each vendor's OS conventions.
pub fn framework_app_root() -> anyhow::Result<PathBuf> {
    if cfg!(target_os = "macos") {
        framework_home_path("", "Library/Application Support")
    } else if cfg!(windows) {
        framework_home_path("APPDATA", "AppData/Roaming")
    } else {
        framework_home_path("XDG_CONFIG_HOME", ".config")
    }
}

pub fn crommacode_provider_path() -> anyhow::Result<PathBuf> {
    let (variable, root) = if let Some(value) =
        std::env::var_os("CROMMACODE_HOME").filter(|value| !value.is_empty())
    {
        ("CROMMACODE_HOME", PathBuf::from(value))
    } else if let Some(value) = std::env::var_os("BEES_HOME").filter(|value| !value.is_empty()) {
        ("BEES_HOME", PathBuf::from(value))
    } else {
        ("CROMMACODE_HOME", home_dir_required()?.join(".crommacode"))
    };
    anyhow::ensure!(root.is_absolute(), "{variable} must be an absolute path");
    Ok(root.join("model-providers.json"))
}

pub fn crommacode_account_key_path(
    provider_store: &std::path::Path,
    account_id: &str,
) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        provider_store.file_name().and_then(|name| name.to_str()) == Some("model-providers.json"),
        "invalid CrommaCode provider store path"
    );
    anyhow::ensure!(
        !account_id.is_empty()
            && account_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "invalid CrommaCode account identifier"
    );
    let root = provider_store
        .parent()
        .ok_or_else(|| anyhow::anyhow!("CrommaCode provider store has no parent"))?;
    Ok(root.join("keys").join(format!("account.{account_id}.key")))
}

pub fn reasonix_home() -> anyhow::Result<PathBuf> {
    if std::env::var_os("REASONIX_HOME").is_some() {
        return framework_home_path("REASONIX_HOME", ".reasonix");
    }
    if cfg!(windows) {
        Ok(framework_home_path("APPDATA", "AppData/Roaming")?.join("reasonix"))
    } else {
        framework_home_path("", ".reasonix")
    }
}

pub fn vscodium_extensions_root() -> anyhow::Result<PathBuf> {
    framework_home_path("VSCODE_EXTENSIONS", ".vscode-oss/extensions")
}

pub fn copilot_config_root() -> anyhow::Result<PathBuf> {
    if cfg!(windows) && std::env::var_os("XDG_CONFIG_HOME").is_none() {
        framework_home_path("", "AppData/Local")
    } else {
        framework_home_path("XDG_CONFIG_HOME", ".config")
    }
}

pub fn crush_config_paths() -> anyhow::Result<(PathBuf, PathBuf)> {
    let root = if cfg!(windows) {
        framework_home_path("LOCALAPPDATA", "AppData/Local")?
    } else {
        framework_home_path("XDG_CONFIG_HOME", ".config")?
    };
    let config = root.join("crush/crush.json");
    let data = if cfg!(windows) {
        config.clone()
    } else {
        framework_home_path("XDG_DATA_HOME", ".local/share")?.join("crush/crush.json")
    };
    Ok((config, data))
}

fn framework_home_path(variable: &str, default: &str) -> anyhow::Result<PathBuf> {
    let path = match std::env::var_os(variable).filter(|v| !variable.is_empty() && !v.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => home_dir_required()?.join(default),
    };
    anyhow::ensure!(path.is_absolute(), "{variable} must be an absolute path");
    Ok(path)
}
