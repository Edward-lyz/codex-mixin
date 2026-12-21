//! Short-lived, installation-bound UI notices. These do not enter logs.
use super::{LoadedPlugin, now_ms};
use crate::platform::{ensure_owner_only_dir, write_owner_only};
use crate::plugin::contract::PluginToast;
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

// One recent toast per installation is enough to bridge CLI invocations.
// Limit both disk churn and the number shown when a panel is reopened.
const MAX_AGE_MS: u64 = 60_000;
const MIN_INTERVAL_MS: u64 = 2_000;
const MAX_VISIBLE: usize = 8;

#[derive(Serialize, Deserialize)]
struct Pending {
    revision: String,
    at: u64,
    notice: PluginToast,
}

fn path(root: &Path, id: &str) -> anyhow::Result<PathBuf> {
    crate::plugin::validate_plugin_id(id)?;
    Ok(root.join("notices").join(format!("{id}.json")))
}

fn load(path: &Path) -> Option<Pending> {
    let data = fs::read(path).ok()?;
    serde_json::from_slice(&data).ok()
}

pub(super) fn enqueue(
    root: &Path,
    plugin: &LoadedPlugin,
    mut title: String,
    mut message: String,
    variant: &str,
) -> anyhow::Result<()> {
    let id = &plugin.manifest.id;
    let _effect = plugin.effect_guard(root)?;
    let activation = plugin.activation()?;
    activation.permits("host.toast@1")?;
    ensure!(
        matches!(variant, "info" | "success" | "warning" | "error")
            && title.len() <= 128
            && !message.trim().is_empty()
            && message.len() <= 512
            && !title.chars().chain(message.chars()).any(char::is_control),
        "invalid_input"
    );
    let file = path(root, id)?;
    let now = now_ms();
    ensure!(
        !load(&file).is_some_and(|p| p.revision == activation.grant_revision
            && now.saturating_sub(p.at) < MIN_INTERVAL_MS),
        "rate_limited"
    );
    // Raw JSON-RPC clients don't necessarily use the SDK's credential filter.
    for value in super::load_plugin_secrets(root, id)?
        .values()
        .filter(|v| !v.is_empty())
    {
        title = title.replace(value, "[redacted]");
        message = message.replace(value, "[redacted]");
    }
    ensure_owner_only_dir(file.parent().context("missing notices directory")?)?;
    let pending = Pending {
        at: now,
        revision: activation.grant_revision.clone(),
        notice: PluginToast {
            id: uuid::Uuid::new_v4().to_string(),
            plugin_id: id.clone(),
            title,
            message,
            variant: variant.to_owned(),
        },
    };
    write_owner_only(&file, &serde_json::to_vec(&pending)?)
}

pub(crate) fn pending(root: &Path, plugins: &[LoadedPlugin]) -> Vec<PluginToast> {
    let now = now_ms();
    let mut out = Vec::new();
    for plugin in plugins {
        if !plugin.record.enabled
            || plugin.manifest.schema_version != 2
            || !plugin.allows("host.toast@1")
        {
            continue;
        }
        let Ok(file) = path(root, &plugin.manifest.id) else {
            continue;
        };
        if let Some(p) = load(&file)
            && now.saturating_sub(p.at) < MAX_AGE_MS
            && p.at <= now
            && p.notice.plugin_id == plugin.manifest.id
            && plugin
                .activation()
                .is_ok_and(|a| p.revision == a.grant_revision)
        {
            out.push(p);
        }
    }
    out.sort_by_key(|p| std::cmp::Reverse(p.at));
    out.into_iter()
        .take(MAX_VISIBLE)
        .map(|p| p.notice)
        .collect()
}

pub(crate) fn clear(root: &Path, id: &str) -> anyhow::Result<()> {
    match fs::remove_file(path(root, id)?) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
