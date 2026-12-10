//! The host owns the transaction, its credential revision, expiry, origin and commit point.
use super::*;
use crate::plugin::negotiation::{AuthBinding, origin};
use crate::plugin_host::store::{commit_credential, credential_snapshot};
use std::time::Duration;
pub(super) async fn run<F>(
    root: &Path,
    plugin: &LoadedPlugin,
    action_id: &str,
    binding: AuthBinding,
    open: F,
) -> anyhow::Result<ActionExecutionResult>
where
    F: FnOnce(&str) -> anyhow::Result<()> + Send + 'static,
{
    let a = plugin.activation()?;
    let id = &plugin.manifest.id;
    let (committed, sync) = match binding {
        AuthBinding::SyncModels => {
            a.permits("provider.http@1")?;
            (false, true)
        }
        AuthBinding::AuthRefresh { purpose } => {
            SHARED_SIDECAR_POOL
                .refresh_credential(root, plugin, &purpose, "user")
                .await?;
            (true, false)
        }
        AuthBinding::AuthBrowser {
            purpose,
            post_sync_models,
        } => {
            a.permits("auth.browser@1")?;
            let purpose = plugin.credential_key(&purpose)?;
            ensure!(
                plugin.credential_keys("auth.complete")?.contains(&purpose),
                "permission_denied: login credential"
            );
            // Capture before auth.begin, never from the plugin reply or just before commit.
            let snapshot = credential_snapshot(root, id, &purpose)?;
            let deadline = now_ms().saturating_add(195_000);
            let raw=SHARED_SIDECAR_POOL.call_plugin(root,plugin,"auth.begin",json!({"action_id":action_id,"purpose":purpose,"credential_revision":snapshot.revision})).await?;
            let link = raw["authorization_url"]
                .as_str()
                .context("missing authorization URL")?;
            ensure!(
                link.len() <= 8192 && a.auth_origins.contains(&origin(link, false)?),
                "permission_denied: auth origin"
            );
            let state = raw["state"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 1024)
                .context("invalid authorization state")?;
            let deadline = deadline.min(
                raw["expires_at_ms"]
                    .as_u64()
                    .context("missing authorization expiry")?,
            );
            ensure!(now_ms() < deadline, "expired authorization");
            plugin.check_current(root)?;
            let url = link.to_owned();
            tokio::task::spawn_blocking(move || open(&url))
                .await?
                .map_err(|_| anyhow!("cannot open authorized login URL"))?;
            let remaining = deadline.saturating_sub(now_ms());
            ensure!(remaining > 0, "expired authorization");
            let raw=SHARED_SIDECAR_POOL.call_plugin_with_timeout(root,plugin,"auth.complete",json!({"state":state,"purpose":purpose,"credential_revision":snapshot.revision}),Duration::from_millis(remaining)).await?;
            commit_credential(
                root,
                plugin,
                &purpose,
                "auth.complete",
                &snapshot,
                raw,
                deadline,
            )?;
            (true, post_sync_models)
        }
    };
    let (ok, message, stage) = if sync {
        match sync_provider_plugin(id).await {
            Ok(n) => (true, format!("Synced {n} models."), "sync"),
            Err(_) if committed => (
                true,
                "Signed in; model sync failed and can be retried separately.".into(),
                "sync_pending",
            ),
            Err(_) => (false, "Model sync failed.".into(), "sync_failed"),
        }
    } else {
        (true, "Credential updated.".into(), "complete")
    };
    Ok(ActionExecutionResult {
        plugin_id: id.clone(),
        action_id: action_id.into(),
        ok,
        message,
        data: Some(json!({"committed":committed,"stage":stage})),
        view: None,
        health_updates: vec![],
    })
}
