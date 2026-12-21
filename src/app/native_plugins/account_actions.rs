use std::{collections::BTreeSet, path::Path, time::Duration};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::accounts::account_slot;
use crate::plugin_host::{
    LoadedPlugin, SHARED_SIDECAR_POOL, load_plugin, load_plugin_secrets, root,
    sidecar::CliProgress,
    store::{checkin_account_ref, credential_snapshot},
};

const MAX_CARD_ACTIONS: usize = 4;
const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);

pub enum AccountActionCommand {
    List,
    Run {
        action: String,
        confirmed: bool,
        confirmation: Option<String>,
    },
    CliStatus,
}

#[derive(Deserialize, Serialize)]
struct CardAction {
    id: String,
    label: String,
    #[serde(default)]
    confirm: Option<String>,
}

pub async fn account_action(
    id: &str,
    purpose: Option<&str>,
    command: AccountActionCommand,
) -> anyhow::Result<Value> {
    let root = root()?;
    let plugin = load_plugin(&root, id)?;
    if matches!(command, AccountActionCommand::CliStatus) {
        plugin.activation()?.permits("auth.vendor_cli@1")?;
        return Ok(json!({"plugin_id":id,"installed":cli_installed(&root, &plugin).await?}));
    }
    plugin.activation()?.permits("auth.actions@1")?;
    let slot = account_slot(&plugin, purpose)?;
    ensure!(
        plugin.credential_keys("auth.action")?.contains(&slot),
        "permission_denied: account action credential"
    );
    ensure!(
        load_plugin_secrets(&root, id)?
            .get(&slot)
            .is_some_and(|key| !key.trim().is_empty()),
        "active account required"
    );
    let snapshot = credential_snapshot(&root, id, &slot)?;
    let account_ref = checkin_account_ref(id, &slot, &snapshot);
    let context = json!({"purpose":slot,"account_ref":account_ref});
    let raw = SHARED_SIDECAR_POOL
        .call_plugin(&root, &plugin, "auth.actions", context.clone())
        .await?;
    let actions = project_actions(&raw)?;
    let activation = plugin.activation()?;
    let confirmation_for = |action: &CardAction| -> anyhow::Result<String> {
        let data = serde_json::to_vec(&json!([
            id,
            slot,
            account_ref,
            activation.install_revision,
            activation.grant_revision,
            action
        ]))?;
        Ok(crate::plugin_host::sha256_hex(&data))
    };
    if let AccountActionCommand::Run {
        action,
        confirmed,
        confirmation,
    } = command
    {
        let picked = actions
            .iter()
            .find(|entry| entry.id == action)
            .context("account action is unavailable")?;
        ensure!(confirmed, "account action requires --confirm");
        ensure!(
            confirmation.as_deref() == Some(&confirmation_for(picked)?),
            "account action confirmation is stale; list actions again"
        );
        let mut context = context;
        context["action_id"] = json!(picked.id);
        let result = SHARED_SIDECAR_POOL
            .call_plugin(&root, &plugin, "auth.action", context)
            .await?;
        ensure!(
            result["ok"]
                .as_bool()
                .context("invalid account action response")?,
            "account action failed"
        );
        return Ok(json!({"plugin_id":id,"action_id":picked.id,"ok":true}));
    }
    let actions: Vec<Value> = actions
        .iter()
        .map(|action| {
            let mut wire = serde_json::to_value(action)?;
            wire["confirmation"] = json!(confirmation_for(action)?);
            Ok::<_, anyhow::Error>(wire)
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(json!({"plugin_id":id,"slot":slot,"actions":actions}))
}

pub async fn install_account_cli(
    id: &str,
    confirmed: bool,
    mut progress: impl FnMut(u64, Option<u64>),
) -> anyhow::Result<Value> {
    ensure!(confirmed, "vendor CLI installation requires --confirm");
    let root = root()?;
    let plugin = load_plugin(&root, id)?;
    plugin.activation()?.permits("auth.vendor_cli@1")?;
    if cli_installed(&root, &plugin).await? {
        return Ok(json!({"plugin_id":id,"installed":true}));
    }
    let (publisher, mut updates) = tokio::sync::watch::channel(CliProgress::default());
    let mut progress_open = true;
    let install =
        SHARED_SIDECAR_POOL.install_vendor_cli(&root, &plugin, INSTALL_TIMEOUT, publisher);
    let mut install = std::pin::pin!(install);
    let mut stop = std::pin::pin!(tokio::signal::ctrl_c());
    let response = loop {
        tokio::select! {
            result = &mut install => break result?,
            _ = &mut stop => anyhow::bail!("vendor CLI installation cancelled"),
            changed = updates.changed(), if progress_open => {
                progress_open = changed.is_ok();
                if progress_open {
                    let update = *updates.borrow_and_update();
                    progress(update.done, update.total);
                }
            }
        }
    };
    ensure!(
        cli_installed(&root, &plugin).await?,
        "vendor CLI installation did not complete"
    );
    let final_progress = *updates.borrow();
    let download = if final_progress.done > 0 {
        Some(json!({"done":final_progress.done,"total": final_progress.total}))
    } else {
        response["progress"].as_object().and_then(|progress| {
            let done = progress.get("done")?.as_u64()?;
            let total = progress.get("total").and_then(Value::as_u64);
            if total.is_some_and(|total| done > total) {
                return None;
            }
            Some(json!({ "done":done, "total":total }))
        })
    };
    Ok(json!({"plugin_id":id,"installed":true,"progress":download}))
}

fn project_actions(raw: &Value) -> anyhow::Result<Vec<CardAction>> {
    let rows = raw["actions"]
        .as_array()
        .context("invalid account actions response")?;
    let mut actions = Vec::new();
    let mut ids = BTreeSet::new();
    for row in rows {
        let Ok(entry) = serde_json::from_value::<CardAction>(row.clone()) else {
            continue;
        };
        if !safe_text(&entry.label, 80)
            || !safe_text(&entry.id, 40)
            || !entry
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
            || !entry
                .confirm
                .as_ref()
                .is_none_or(|text| safe_text(text, 300))
            || !ids.insert(entry.id.clone())
        {
            continue;
        }
        actions.push(entry);
        if actions.len() == MAX_CARD_ACTIONS {
            break;
        }
    }
    Ok(actions)
}

async fn cli_installed(root: &Path, plugin: &LoadedPlugin) -> anyhow::Result<bool> {
    let reply = SHARED_SIDECAR_POOL
        .call_plugin(root, plugin, "auth.cli_installed", json!({}))
        .await?;
    reply["installed"]
        .as_bool()
        .context("invalid vendor CLI status")
}

fn safe_text(value: &str, max_len: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max_len && !value.chars().any(char::is_control)
}
