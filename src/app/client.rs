use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::app::error::OperationError;
use crate::clients::claude::{self, ProfileAccess};
use crate::config::{
    ensure_gateway_client_key, ensure_gateway_client_key_at_path, gateway_client_key_exists,
    gateway_client_key_exists_at_path, revoke_gateway_client_key_at_path, stored_config_path,
};
use crate::gateway_access::GatewayClient;

// The profile index stays with this installation when a portable backup
// replaces config.json. A key fingerprint lets us recognize our own settings
// after that import without storing another usable credential.
struct ClaudeProfiles {
    _state: Option<fs::File>,
    _lock: fs::File,
    index: PathBuf,
    paths: BTreeMap<PathBuf, String>,
    key: Option<String>,
}

fn claude_key_fingerprint(key: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, key.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl ClaudeProfiles {
    fn open() -> anyhow::Result<Self> {
        let state = crate::config::lock_state_for_write()?;
        let index = stored_config_path().with_added_extension("claude-profiles.json");
        if let Some(parent) = index.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(index.with_extension("lock"))?;
        // Startup refreshes catalogs in the background, so a CLI request
        // may arrive while that process is still checking the same files.
        crate::platform::lock_exclusive(&lock).context("lock Claude profile index")?;
        let key = crate::config::load_stored_config_read_only()?
            .and_then(|config| config.gateway_client_keys.claude);
        let mut paths = BTreeMap::new();
        anyhow::ensure!(!index.is_symlink(), "invalid Claude profile index");
        if index.try_exists()? {
            #[derive(serde::Deserialize)]
            #[serde(untagged)]
            enum Index {
                Registered(BTreeMap<PathBuf, String>),
                Paths(BTreeSet<PathBuf>),
            }
            paths = match serde_json::from_slice(&fs::read(&index)?)
                .context("read Claude profile index")?
            {
                Index::Registered(paths) => paths,
                Index::Paths(paths) => paths
                    .into_iter()
                    .map(|path| (path, String::new()))
                    .collect(),
            };
            anyhow::ensure!(
                paths.keys().all(|path| path.is_absolute()),
                "invalid Claude profile path"
            );
        } else if let Some(key) = &key {
            // A default profile may predate profile tracking.
            let default = crate::platform::home_dir_required()?.join(".claude/settings.json");
            if let ProfileAccess::Managed(token) = claude::profile_access(&default, false)?
                && token == *key
            {
                paths.insert(default, claude_key_fingerprint(key));
            }
        }
        Ok(Self {
            _state: state,
            _lock: lock,
            index,
            paths,
            key,
        })
    }

    fn owns(&self, path: &Path, token: &str) -> bool {
        self.key.as_deref() == Some(token)
            || self
                .paths
                .get(path)
                .is_some_and(|saved| *saved == claude_key_fingerprint(token))
    }

    fn access(&self, settings: &Path) -> anyhow::Result<ProfileAccess> {
        let access = claude::profile_access(settings, self.paths.contains_key(settings))?;
        if let ProfileAccess::MissingMarker(token) = &access
            && self.owns(settings, token)
        {
            anyhow::bail!(
                "Claude Code still uses this gateway but its managed marker is missing; restore the settings backup: {}",
                settings.display()
            );
        }
        Ok(access)
    }

    fn should_sync(&self, settings: &Path) -> anyhow::Result<bool> {
        match self.access(settings)? {
            ProfileAccess::Unmanaged | ProfileAccess::MissingMarker(_) => Ok(false),
            // Only a tokenless legacy profile can be initialized without
            // an existing key or local registration.
            ProfileAccess::MarkerOnly
                if self.key.is_none() && !self.paths.contains_key(settings) =>
            {
                Ok(true)
            }
            ProfileAccess::Managed(token) if self.owns(settings, &token) => Ok(true),
            _ => anyhow::bail!(
                "cannot verify Claude Code credential ownership; reconnect this profile explicitly with 'codex-mixin connect claude': {}",
                settings.display()
            ),
        }
    }

    fn save(&self) -> anyhow::Result<()> {
        crate::platform::write_owner_only(&self.index, &serde_json::to_vec(&self.paths)?)
    }
}

/// Connect, refresh the catalog or repair the gateway credential under the
/// same lock. Automatic sync must recheck ownership after acquiring it.
pub fn update_claude_profile(
    settings: &Path,
    managed_only: bool,
    update: impl FnOnce(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<bool> {
    let mut profiles = ClaudeProfiles::open()?;
    if managed_only && !profiles.should_sync(settings)? {
        return Ok(false);
    }
    let key_existed = profiles.key.is_some();
    let key = match &profiles.key {
        Some(key) => key.clone(),
        None => ensure_gateway_client_key(GatewayClient::Claude)?,
    };
    anyhow::ensure!(
        !key.is_empty() && key.trim() == key,
        "invalid Claude gateway key"
    );
    // Publish before rendering so an interrupted connect never leaves a
    // working profile unaccounted for when another one disconnects.
    let old = profiles
        .paths
        .insert(settings.to_owned(), claude_key_fingerprint(&key));
    let result = profiles.save().and_then(|()| update(&key));
    if result.is_err() {
        match old {
            Some(record) => {
                profiles.paths.insert(settings.to_owned(), record);
            }
            None => {
                profiles.paths.remove(settings);
            }
        }
        let rollback = profiles.save();
        // As with sync_managed_client_key, startup retains an issued key for
        // an already managed client. Only a fresh installation rolls it back.
        let failure = if managed_only {
            result
        } else {
            finish_client_install(GatewayClient::Claude, key_existed, result)
        };
        if let (Err(error), Err(rollback)) = (&failure, rollback) {
            anyhow::bail!(
                "{error:#}; Claude profile registration rollback also failed: {rollback:#}"
            );
        }
        return failure;
    }
    result
}

/// A restored backup omits the listener. Service start has persisted the
/// actual bound port before it asks us to repair the selected profile.
pub fn sync_claude_profile_key(settings: &Path) -> anyhow::Result<()> {
    update_claude_profile(settings, true, |key| {
        let bind = crate::config::load_stored_config_read_only()?
            .and_then(|config| config.gateway_bind)
            .map(|bind| bind.parse::<std::net::SocketAddr>())
            .transpose()?;
        let base_url = bind.map(|bind| format!("http://{}", crate::config::client_address(bind)));
        claude::sync_connection(settings, key, base_url.as_deref())
    })
    .map(|_| ())
}

/// Reporting hooks run independently of model and key sync. Never let a
/// background refresh edit another gateway's settings after sync declined it.
pub fn sync_owned_claude_hooks(
    settings: &Path,
    sync: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if !settings.try_exists()? {
        return Ok(());
    }
    let profiles = ClaudeProfiles::open()?;
    if let ProfileAccess::Managed(token) = profiles.access(settings)?
        && profiles.owns(settings, &token)
    {
        sync(settings)?;
    }
    Ok(())
}

/// Explicit disconnect restores only the selected file. Restoring quit checks
/// all known profiles before it touches any of them or allows the service to stop.
pub fn restore_claude_profiles(
    settings: &Path,
    all: bool,
    mut cleanup_hooks: impl FnMut(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    let mut profiles = ClaudeProfiles::open()?;
    let mut candidates = profiles.paths.keys().cloned().collect::<BTreeSet<_>>();
    candidates.insert(settings.to_owned());
    let target = if all {
        None
    } else {
        Some(settings.canonicalize()?)
    };
    let mut restore = BTreeMap::new();
    let mut key_in_use = false;
    for path in candidates {
        let token = match profiles.access(&path)? {
            ProfileAccess::Managed(token) => token,
            ProfileAccess::MarkerOnly => {
                anyhow::bail!("managed Claude Code token is missing: {}", path.display())
            }
            ProfileAccess::Unmanaged | ProfileAccess::MissingMarker(_) => {
                profiles.paths.remove(&path);
                continue;
            }
        };
        if !profiles.owns(&path, &token) {
            anyhow::ensure!(
                all || path != settings,
                "Claude Code credential changed: {}",
                path.display()
            );
            continue;
        }
        let canonical = path.canonicalize()?;
        if target.as_ref().is_some_and(|target| *target != canonical) {
            // Keep the registration even if an imported config no longer
            // holds this key. Startup can then safely reissue it.
            key_in_use |= profiles.key.as_deref() == Some(token.as_str());
            continue;
        }
        let prepared = claude::prepare_restore(&path, Some(&token))?;
        profiles.paths.remove(&path);
        restore.insert(canonical, (path, prepared));
    }
    if restore.is_empty() {
        anyhow::ensure!(
            all,
            "Claude Code settings are not managed by codex-mixin: {}",
            settings.display()
        );
        return Ok(false);
    }
    for (path, prepared) in restore.into_values() {
        prepared.apply(&path)?;
        cleanup_hooks(&path)?;
    }
    if !key_in_use && profiles.key.is_some() {
        crate::config::mutate_stored_config(|config| {
            if config.gateway_client_keys.claude == profiles.key {
                config.gateway_client_keys.revoke(GatewayClient::Claude);
            }
            Ok(())
        })
        .map_err(|source| OperationError::AfterCommit {
            stage: "Claude gateway key revocation",
            source,
        })?;
    }
    profiles
        .save()
        .map_err(|source| OperationError::AfterCommit {
            stage: "Claude profile registration cleanup",
            source,
        })?;
    Ok(true)
}

pub fn install_with_client_key<T>(
    client: GatewayClient,
    install: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let key_existed = gateway_client_key_exists(client.clone())?;
    ensure_gateway_client_key(client.clone())?;
    finish_client_install(client, key_existed, install())
}

pub async fn install_with_client_key_async<T>(
    client: GatewayClient,
    install: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let key_existed = gateway_client_key_exists(client.clone())?;
    ensure_gateway_client_key(client.clone())?;
    finish_client_install(client, key_existed, install.await)
}

pub async fn install_and_verify_with_client_key_async<T, InstallFut, VerifyFut, RollbackFut>(
    client: GatewayClient,
    install: impl FnOnce() -> InstallFut,
    verify: impl FnOnce() -> VerifyFut,
    rollback: impl FnOnce() -> RollbackFut,
) -> anyhow::Result<T>
where
    InstallFut: Future<Output = anyhow::Result<T>>,
    VerifyFut: Future<Output = anyhow::Result<()>>,
    RollbackFut: Future<Output = anyhow::Result<()>>,
{
    install_and_verify_with_client_key_at_path(
        &stored_config_path(),
        client,
        install,
        verify,
        rollback,
    )
    .await
}

pub async fn install_and_verify_with_client_key_at_path<T, InstallFut, VerifyFut, RollbackFut>(
    config_path: &Path,
    client: GatewayClient,
    install: impl FnOnce() -> InstallFut,
    verify: impl FnOnce() -> VerifyFut,
    rollback: impl FnOnce() -> RollbackFut,
) -> anyhow::Result<T>
where
    InstallFut: Future<Output = anyhow::Result<T>>,
    VerifyFut: Future<Output = anyhow::Result<()>>,
    RollbackFut: Future<Output = anyhow::Result<()>>,
{
    let key_existed = gateway_client_key_exists_at_path(config_path, client.clone())?;
    ensure_gateway_client_key_at_path(config_path, client.clone())?;
    let installed = match install().await {
        Ok(value) => value,
        Err(error) => {
            return finish_client_install_at_path(config_path, client, key_existed, Err(error));
        }
    };
    match verify().await {
        Ok(()) => Ok(installed),
        Err(verify_error) => {
            let combined = match rollback().await {
                Ok(()) => verify_error,
                Err(rollback_error) => anyhow::anyhow!(
                    "{verify_error:#}; agent configuration rollback also failed: {rollback_error:#}"
                ),
            };
            finish_client_install_at_path(config_path, client, key_existed, Err(combined))
        }
    }
}

pub fn sync_managed_client_key(
    client: GatewayClient,
    is_managed: impl FnOnce() -> anyhow::Result<bool>,
    sync: impl FnOnce(&str) -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    if !is_managed()? {
        return Ok(false);
    }
    let key = ensure_gateway_client_key(client)?;
    sync(&key)?;
    Ok(true)
}

fn finish_client_install<T>(
    client: GatewayClient,
    key_existed: bool,
    result: anyhow::Result<T>,
) -> anyhow::Result<T> {
    finish_client_install_at_path(&stored_config_path(), client, key_existed, result)
}

fn finish_client_install_at_path<T>(
    config_path: &Path,
    client: GatewayClient,
    key_existed: bool,
    result: anyhow::Result<T>,
) -> anyhow::Result<T> {
    match result {
        Ok(change) => Ok(change),
        Err(error) if key_existed => Err(error),
        Err(error) => match revoke_gateway_client_key_at_path(config_path, client) {
            Ok(()) => Err(error),
            Err(revoke_error) => Err(anyhow::anyhow!(
                "{error:#}; gateway client key rollback also failed: {revoke_error:#}"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        StoredGatewayConfig, load_stored_config_from_path, save_stored_config_to_path,
    };

    #[tokio::test]
    async fn install_and_verify_rolls_back_config_and_key_on_verify_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config.json");
        let marker_path = dir.path().join("agent-managed.json");
        save_stored_config_to_path(&config_path, &StoredGatewayConfig::default())
            .expect("seed config");

        let client = GatewayClient::framework("custom-agent");
        let marker_for_install = marker_path.clone();
        let marker_for_rollback = marker_path.clone();
        let err = install_and_verify_with_client_key_at_path(
            &config_path,
            client.clone(),
            || async move {
                std::fs::write(&marker_for_install, "{\"managed\":true}\n")?;
                Ok(())
            },
            || async { anyhow::bail!("gateway not ready") },
            || async move {
                if marker_for_rollback.exists() {
                    std::fs::remove_file(&marker_for_rollback)?;
                }
                Ok(())
            },
        )
        .await
        .expect_err("verification failure must fail install transaction");
        assert!(
            err.to_string().contains("gateway not ready"),
            "unexpected error: {err:#}"
        );
        assert!(
            !marker_path.exists(),
            "rollback must remove written agent config/marker on verify failure"
        );
        assert!(
            !gateway_client_key_exists_at_path(&config_path, client.clone())
                .expect("check revoked client key"),
            "verify failure must revoke freshly issued client key"
        );

        let marker_for_retry = marker_path.clone();
        install_and_verify_with_client_key_at_path(
            &config_path,
            client.clone(),
            || async move {
                std::fs::write(&marker_for_retry, "{\"managed\":true}\n")?;
                Ok(())
            },
            || async { Ok(()) },
            || async { Ok(()) },
        )
        .await
        .expect("retry after failed connect must heal cleanly");
        assert!(marker_path.exists());
        let stored = load_stored_config_from_path(&config_path)
            .expect("load config")
            .expect("config present");
        let persisted_key = stored
            .gateway_client_keys
            .get(client)
            .expect("client key persisted on retry");
        assert!(persisted_key.starts_with("cmc1_custom-agent_"));
    }
}
