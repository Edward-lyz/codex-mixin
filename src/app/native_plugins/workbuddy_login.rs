use std::path::Path;
use std::time::Duration;

use anyhow::{Context, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::{
    ActionExecutionResult, LoadedPlugin, SHARED_SIDECAR_POOL, effective_settings, load_plugin,
    sync_provider_plugin, update_plugin_secrets,
};
use crate::plugin::SecretAccess;

#[derive(Deserialize)]
struct BrowserAuthorization {
    url: String,
    state: String,
}

fn region(plugin: &LoadedPlugin) -> &'static str {
    let settings = effective_settings(&plugin.manifest, &plugin.record.settings);
    if settings.get("region").and_then(Value::as_str) == Some("intl") {
        "intl"
    } else {
        "cn"
    }
}

pub(super) async fn run(
    root: &Path,
    plugin: &LoadedPlugin,
) -> anyhow::Result<ActionExecutionResult> {
    let id = &plugin.manifest.id;
    ensure!(
        plugin.manifest.permissions.secrets == SecretAccess::OwnNamespace,
        "WorkBuddy requires access to its encrypted credential store"
    );
    let login_region = region(plugin);
    let raw = SHARED_SIDECAR_POOL
        .call_plugin(root, plugin, "auth.begin", json!({}))
        .await?;
    let BrowserAuthorization { url, state } =
        serde_json::from_value(raw).context("invalid WorkBuddy browser authorization")?;
    let url = Url::parse(&url).context("invalid WorkBuddy browser sign-in URL")?;
    let expected_host = if login_region == "intl" {
        "www.workbuddy.ai"
    } else {
        "www.workbuddy.cn"
    };
    ensure!(
        url.scheme() == "https"
            && url.host_str() == Some(expected_host)
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "WorkBuddy did not return an official sign-in URL"
    );
    ensure!(
        !state.is_empty() && state.len() <= 1024,
        "WorkBuddy returned an invalid sign-in state"
    );
    tokio::task::spawn_blocking(move || crate::platform::oauth::open_oauth_url(url.as_str()))
        .await
        .context("join WorkBuddy browser launcher")??;

    let session = SHARED_SIDECAR_POOL
        .call_plugin_with_timeout(
            root,
            plugin,
            "auth.complete",
            json!({ "state": state }),
            Duration::from_secs(195),
        )
        .await?;
    ensure!(
        ["accessToken", "userId"].into_iter().all(|key| session
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())),
        "WorkBuddy did not return a usable account session"
    );
    let current = load_plugin(root, id)?;
    ensure!(
        current.record.enabled
            && current.record.installed_at_ms == plugin.record.installed_at_ms
            && region(&current) == login_region,
        "WorkBuddy changed during sign-in. Start browser sign-in again."
    );
    let key = format!("browser_session_{login_region}");
    update_plugin_secrets(root, id, |secrets| {
        secrets.insert(key, session.to_string());
        true
    })?;

    let message = match sync_provider_plugin(id).await {
        Ok(count) => format!("Signed in to WorkBuddy. Synced {count} models."),
        Err(_) => "Signed in to WorkBuddy. Model sync failed; use Sync models to retry.".to_owned(),
    };
    Ok(ActionExecutionResult {
        plugin_id: id.clone(),
        action_id: "browser_login".to_owned(),
        ok: true,
        message,
        data: None,
        view: None,
        health_updates: Vec::new(),
    })
}
