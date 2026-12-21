use std::{io::Read, path::PathBuf};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::plugin_host::{
    LoadedPlugin, SHARED_SIDECAR_POOL,
    account_checkins::{Controls, Schedule, controls_path, read, status, write},
    load_plugin, root,
    store::{
        AccountChange, change_account_profile, credential_snapshot, parse_credential_update,
        query_account_profiles,
    },
};

const MAX_IMPORT_BYTES: usize = 128 * 1024;
const MAX_CALLS: usize = 100;

pub enum AccountCommand {
    List,
    Import {
        name: String,
        file: PathBuf,
        provider_format: bool,
    },
    Use {
        name: String,
    },
    Remove {
        name: String,
    },
    Refresh,
    Calls {
        since_ms: u64,
        limit: usize,
    },
    Checkin(AccountCheckinCommand),
}

pub enum AccountCheckinCommand {
    Status,
    Schedule { at: String, timezone: String },
    ClearSchedule,
    Switch { enabled: bool },
}

pub async fn manage_account(
    id: &str,
    purpose: Option<&str>,
    command: AccountCommand,
) -> anyhow::Result<Value> {
    let root = root()?;
    let plugin = load_plugin(&root, id)?;
    let command = match command {
        AccountCommand::Checkin(checkin) => {
            let purpose = purpose.map(str::to_owned);
            return tokio::task::spawn_blocking(move || {
                manage_checkin(&root, &plugin, purpose.as_deref(), checkin)
            })
            .await?;
        }
        command => command,
    };
    let slot = account_slot(&plugin, purpose)?;
    let update = match command {
        AccountCommand::List => None,
        AccountCommand::Calls { since_ms, limit } => {
            return calls(&root, &plugin, &slot, since_ms, limit).await;
        }
        AccountCommand::Refresh => {
            SHARED_SIDECAR_POOL
                .refresh_credential(&root, &plugin, &slot, "user")
                .await?;
            None
        }
        AccountCommand::Import {
            name,
            file,
            provider_format,
        } => {
            let expected = if provider_format {
                plugin.activation()?.permits("auth.import@1")?;
                ensure!(
                    plugin.credential_keys("auth.import")?.contains(&slot),
                    "permission_denied: import credential scope"
                );
                Some(credential_snapshot(&root, id, &slot)?)
            } else {
                None
            };
            let content = tokio::task::spawn_blocking(move || {
                ensure!(
                    std::fs::metadata(&file)
                        .context("inspect credential file")?
                        .is_file(),
                    "credential import requires a regular file"
                );
                let file = std::fs::File::open(file).context("open credential file")?;
                let mut content = String::new();
                file.take((MAX_IMPORT_BYTES + 1) as u64)
                    .read_to_string(&mut content)
                    .context("credential file must contain UTF-8 text")?;
                ensure!(
                    content.len() <= MAX_IMPORT_BYTES,
                    "credential file exceeds 128 KiB"
                );
                Ok::<_, anyhow::Error>(content.trim().to_owned())
            })
            .await??;
            let (value, expires_at_ms) = if let Some(expected) = &expected {
                let result = SHARED_SIDECAR_POOL
                    .call_plugin(
                        &root,
                        &plugin,
                        "auth.import",
                        json!({
                            "purpose":slot,"text":content,"credential_revision":expected.revision
                        }),
                    )
                    .await?;
                let (value, expires_at_ms) = parse_credential_update(&slot, expected, &result)?;
                (value.to_owned(), expires_at_ms)
            } else {
                (content, None)
            };
            Some((
                name,
                AccountChange::Import {
                    value,
                    expires_at_ms,
                    expected,
                },
            ))
        }
        AccountCommand::Use { name } => Some((name, AccountChange::Use)),
        AccountCommand::Remove { name } => Some((name, AccountChange::Remove)),
        AccountCommand::Checkin(_) => anyhow::bail!("check-in command already dispatched"),
    };
    let changed = update.is_some();
    let directory = plugin.dir.clone();
    let result = tokio::task::spawn_blocking(move || {
        if let Some((name, change)) = update {
            change_account_profile(&root, &plugin, &slot, &name, change)?;
        }
        query_account_profiles(&root, &plugin.manifest.id, &slot)
    })
    .await??;
    if changed {
        SHARED_SIDECAR_POOL.evict_installation(&directory).await;
    }
    Ok(result)
}

fn manage_checkin(
    root: &std::path::Path,
    plugin: &LoadedPlugin,
    purpose: Option<&str>,
    operation: AccountCheckinCommand,
) -> anyhow::Result<Value> {
    plugin.activation()?.permits("auth.checkin@1")?;
    if matches!(operation, AccountCheckinCommand::Status) {
        return status(root, plugin);
    }
    {
        let hold = crate::plugin_host::store::lock_state(root)?;
        let current = crate::plugin_host::load_state(root)?
            .plugins
            .remove(&plugin.manifest.id);
        ensure!(
            current.is_some_and(|record| record == plugin.record),
            "check-in installation changed"
        );
        let path = controls_path(root, &plugin.manifest.id);
        let mut controls: Controls = read(&path)?;
        match operation {
            AccountCheckinCommand::Schedule { at, timezone } => {
                controls.schedule = Some(Schedule::parse(&at, &timezone)?)
            }
            AccountCheckinCommand::ClearSchedule => controls.schedule = None,
            AccountCheckinCommand::Switch { enabled } => {
                let slot = account_slot(plugin, purpose)?;
                let report = status(root, plugin)?;
                let account = report["accounts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|account| account["slot"] == slot)
                    .and_then(|account| account["account_ref"].as_str())
                    .context(
                        "no configured and approved check-in credential in the selected slot",
                    )?;
                if enabled {
                    controls.disabled_accounts.remove(account);
                } else {
                    controls.disabled_accounts.insert(account.to_owned());
                }
            }
            AccountCheckinCommand::Status => {}
        }
        write(&path, &controls)?;
        drop(hold);
    }
    status(root, plugin)
}

pub(super) fn account_slot(plugin: &LoadedPlugin, purpose: Option<&str>) -> anyhow::Result<String> {
    let activation = plugin.activation()?;
    let provider = plugin
        .manifest
        .capabilities
        .provider
        .as_ref()
        .context("account provider required")?;
    let purpose = purpose
        .or(provider.credential_purpose.as_deref())
        .context("supply --purpose for a provider without a default credential")?;
    let slot = plugin.credential_key(purpose)?;
    for (capability, method) in [
        ("auth.browser@1", "auth.complete"),
        ("auth.refresh@1", "auth.refresh"),
        ("auth.checkin@1", "auth.checkin"),
        ("auth.calls@1", "auth.calls"),
        ("auth.interactive@1", "auth.callback"),
        ("auth.import@1", "auth.import"),
        ("auth.actions@1", "auth.action"),
        ("host.reports.accounts@1", "host.reports.accounts"),
        ("provider.account_pool@1", "provider.account_pool"),
    ] {
        if activation.accepted.contains(capability)
            && plugin.credential_keys(method)?.contains(&slot)
        {
            return Ok(slot);
        }
    }
    anyhow::bail!("permission_denied: account credential is outside the granted scopes")
}

#[derive(Deserialize, Serialize)]
struct AccountCall {
    id: String,
    at_ms: u64,
    model: String,
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    cached_tokens: u64,
}

async fn calls(
    root: &std::path::Path,
    plugin: &LoadedPlugin,
    slot: &str,
    since_ms: u64,
    limit: usize,
) -> anyhow::Result<Value> {
    plugin.activation()?.permits("auth.calls@1")?;
    ensure!(
        plugin.credential_keys("auth.calls")?.contains(slot),
        "permission_denied: call history credential"
    );
    ensure!(
        (1..=MAX_CALLS).contains(&limit),
        "call history limit must be 1..=100"
    );
    let response = SHARED_SIDECAR_POOL
        .call_plugin(
            root,
            plugin,
            "auth.calls",
            json!({"purpose": slot, "since_ms": since_ms, "limit": limit}),
        )
        .await?;
    let rows = response["calls"]
        .as_array()
        .context("invalid call history response")?;
    ensure!(
        rows.len() <= limit,
        "call history response exceeds requested limit"
    );
    let mut calls = Vec::with_capacity(rows.len());
    for row in rows {
        let mut row: AccountCall = serde_json::from_value(row.clone())
            .map_err(|_| anyhow::anyhow!("invalid call history row"))?;
        ensure!(
            row.at_ms >= since_ms
                && !row.id.is_empty()
                && row.id.len() <= 256
                && !row.model.is_empty()
                && row.model.len() <= 128
                && row
                    .model
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_./:+@".contains(&byte)),
            "invalid call history row"
        );
        row.id = crate::plugin_host::sha256_hex(row.id.as_bytes());
        calls.push(row);
    }
    Ok(json!({"plugin_id": plugin.manifest.id, "slot": slot, "calls": calls}))
}
