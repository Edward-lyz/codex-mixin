use std::future::Future;
use std::path::Path;

use crate::config::{
    ensure_gateway_client_key, ensure_gateway_client_key_at_path, gateway_client_key_exists,
    gateway_client_key_exists_at_path, revoke_gateway_client_key_at_path, stored_config_path,
};
use crate::gateway_access::GatewayClient;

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
