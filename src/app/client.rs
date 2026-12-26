use std::collections::BTreeSet;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::app::error::OperationError;
use crate::clients::claude;
use crate::config::{
    ensure_gateway_client_key, ensure_gateway_client_key_at_path, gateway_client_key_exists,
    gateway_client_key_exists_at_path, revoke_gateway_client_key_at_path, stored_config_path,
};
use crate::gateway_access::GatewayClient;

// Claude profiles share a single gateway credential. Keep only candidate
// paths beside this Mixin config, never credentials or copies of settings.
struct ClaudeProfiles {
    _lock: fs::File,
    index: PathBuf,
    paths: BTreeSet<PathBuf>,
}

impl ClaudeProfiles {
    fn open() -> anyhow::Result<Self> {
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
        fs2::FileExt::try_lock_exclusive(&lock)
            .context("another Claude profile update is running")?;
        let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
        anyhow::ensure!(!index.is_symlink(), "invalid Claude profile index");
        if index.try_exists()? {
            paths =
                serde_json::from_slice(&fs::read(&index)?).context("read Claude profile index")?;
            anyhow::ensure!(
                paths.iter().all(|path| path.is_absolute()),
                "invalid Claude profile path"
            );
        } else if gateway_client_key_exists(GatewayClient::Claude)? {
            // The default profile can predate profile tracking. Check its
            // marker and credential just like any other candidate on removal.
            paths.insert(crate::platform::home_dir_required()?.join(".claude/settings.json"));
        }
        Ok(Self {
            _lock: lock,
            index,
            paths,
        })
    }

    fn save(&self) -> anyhow::Result<()> {
        crate::platform::write_owner_only(&self.index, &serde_json::to_vec(&self.paths)?)
    }
}

/// Run the CLI's Claude renderer with a registered profile and gateway key.
pub fn install_claude_profile(
    settings: &Path,
    install: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let _state = crate::config::lock_state_for_write()?;
    let mut profiles = ClaudeProfiles::open()?;
    // Publish the candidate first so an interrupted connect cannot leave a
    // working profile unaccounted for when a different one disconnects.
    let added = profiles.paths.insert(settings.to_owned());
    if added {
        profiles.save()?;
    }
    if let Err(error) = install_with_client_key(GatewayClient::Claude, install) {
        if added {
            profiles.paths.remove(settings);
            if let Err(rollback) = profiles.save() {
                anyhow::bail!(
                    "{error:#}; Claude profile registration rollback also failed: {rollback:#}"
                );
            }
        }
        return Err(error);
    }
    Ok(())
}

/// Restore just the selected profile and revoke access after the final user.
pub fn uninstall_claude_profile(settings: &Path) -> anyhow::Result<()> {
    let _state = crate::config::lock_state_for_write()?;
    let mut profiles = ClaudeProfiles::open()?;
    let key = crate::config::load_stored_config_read_only()?
        .and_then(|config| config.gateway_client_keys.claude);
    let mut remaining = BTreeSet::new();
    if let Some(key) = &key {
        for other in &profiles.paths {
            if other != settings
                && claude::uses_client_key(other, key)?
                && other.canonicalize()? != settings.canonicalize()?
            {
                remaining.insert(other.clone());
            }
        }
    }
    claude::uninstall(settings)?;
    if remaining.is_empty() && key.is_some() {
        crate::config::mutate_stored_config(|config| {
            if config.gateway_client_keys.claude == key {
                config.gateway_client_keys.revoke(GatewayClient::Claude);
            }
            Ok(())
        })
        .map_err(|source| OperationError::AfterCommit {
            stage: "Claude gateway key revocation",
            source,
        })?;
    }
    profiles.paths = remaining;
    profiles
        .save()
        .map_err(|source| OperationError::AfterCommit {
            stage: "Claude profile registration cleanup",
            source,
        })?;
    Ok(())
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
