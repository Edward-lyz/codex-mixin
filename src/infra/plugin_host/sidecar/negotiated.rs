//! Stable plugin API 1.0 only; the legacy first frame and secret envelope are unchanged.
use super::{DEFAULT_RPC_TIMEOUT, MAX_LINE_BYTES, SidecarHandle};
use crate::plugin::{
    PluginManifest, PluginRuntimeKind,
    negotiation::{Activation, HandshakeReply},
};
use crate::plugin_host::{
    InstalledPluginRecord, LoadedPlugin, effective_settings, load_plugin_secrets,
};
use anyhow::Context;
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path};
pub(super) const MAX_IN_FLIGHT: usize = 16;

pub async fn preflight(
    root: &Path,
    stage: &Path,
    manifest: &PluginManifest,
    activation: Activation,
) -> anyhow::Result<Activation> {
    Ok(
        preflight_with_state(root, stage, manifest, activation, None)
            .await?
            .0,
    )
}

pub(crate) async fn preflight_with_state(
    root: &Path,
    stage: &Path,
    manifest: &PluginManifest,
    mut activation: Activation,
    migration: Option<Value>,
) -> anyhow::Result<(Activation, Option<Value>)> {
    if manifest.runtime.kind == PluginRuntimeKind::Declarative {
        return Ok((activation, None));
    }
    let scratch = tempfile::tempdir_in(root)?;
    let plugin = LoadedPlugin {
        manifest: manifest.clone(),
        dir: stage.to_path_buf(),
        data_dir: scratch.path().to_path_buf(),
        record: InstalledPluginRecord {
            activation: Some(activation.clone()),
            plan: None,
            enabled: true,
            source: String::new(),
            installed_at_ms: 0,
            mixin_provider_id: None,
            mixin_agent_id: None,
            settings: Default::default(),
        },
    };
    let handle = SidecarHandle::spawn(root, &plugin, String::new()).await?;
    let result = async {
        activation.accepted = handshake(&handle, &plugin).await?;
        let Some(state) = migration else {
            return Ok((activation, None));
        };
        activation.permits("state.own@1")?;
        let operation = uuid::Uuid::new_v4().to_string();
        let reply = handle
            .call(
                "extension.migrate",
                json!({"call_id":uuid::Uuid::new_v4().to_string(),
            "settings":{},"input":{"state":state,"operation_id":operation}}),
                DEFAULT_RPC_TIMEOUT,
            )
            .await?;
        let update = reply
            .get("state_update")
            .context("migration requires state_update")?;
        anyhow::ensure!(
            update["operation_id"] == operation,
            "mismatched migration operation"
        );
        Ok((activation, Some(update.clone())))
    }
    .await;
    handle.shutdown().await;
    result
}
pub(super) async fn handshake(
    handle: &SidecarHandle,
    plugin: &LoadedPlugin,
) -> anyhow::Result<BTreeSet<String>> {
    let a = plugin.activation()?;
    let reply=handle.call("plugin.handshake",json!({"api":a.api,"offered":a.offered,
        "grants":{"upstream_origins":a.upstream_origins,"auth_origins":a.auth_origins,"credentials":a.credentials},"limits":{"max_frame_bytes":MAX_LINE_BYTES,"max_in_flight":MAX_IN_FLIGHT}}),
        DEFAULT_RPC_TIMEOUT).await?;
    a.accept(
        &plugin.manifest,
        serde_json::from_value::<HandshakeReply>(reply).context("invalid plugin handshake")?,
    )
}
pub(super) fn authorize(p: &LoadedPlugin, method: &str) -> anyhow::Result<()> {
    p.activation()?.permits(match method {
        "provider.prepare_request" | "provider.list_models" | "provider.fetch_quota" => {
            "provider.http@1"
        }
        "auth.begin" | "auth.complete" => "auth.browser@1",
        "auth.refresh" => "auth.refresh@1",
        "agent.render_patches" => "agent.patches@1",
        "probe.plan" | "probe.analyze" => "probe.active@1",
        "ui.render" => "ui.view@1",
        "action.run" => "ui.action@1",
        "observer.on_turn_finished" => "observer.health@1",
        "extension.attempt" => "observe.attempt@1",
        "extension.turn" => "observe.turn@1",
        "extension.tick" => "task.interval@1",
        _ => anyhow::bail!("unsupported v2 method: {method}"),
    })
}
pub(super) fn envelope(
    root: &Path,
    p: &LoadedPlugin,
    method: &str,
    mut input: Value,
) -> anyhow::Result<Value> {
    if method == "provider.prepare_request"
        && let Some(map) = input.as_object_mut()
    {
        let force = map
            .remove("force_refresh")
            .and_then(|f| f.as_bool())
            .unwrap_or(false);
        map.insert(
            "reason".into(),
            json!(if force { "auth_rejected" } else { "request" }),
        );
    }
    let scope = if method == "action.run" {
        format!(
            "action.run/{}",
            input["action_id"].as_str().context("missing action id")?
        )
    } else {
        method.to_string()
    };
    let mut keys = p.credential_keys(&scope)?;
    if method == "auth.complete" {
        keys.clear();
    }
    if method == "auth.refresh" {
        keys.retain(|key| input["purpose"].as_str() == Some(key.as_str()));
    }
    let credentials = if keys.is_empty() {
        Default::default()
    } else {
        let mut values = load_plugin_secrets(root, &p.manifest.id)?;
        values.retain(|key, _| keys.contains(key));
        values
    };
    let mut settings = effective_settings(&p.manifest, &p.record.settings);
    settings.retain(|key, _| {
        p.manifest
            .settings_schema
            .iter()
            .any(|f| &f.key == key && f.kind != crate::plugin::SettingFieldKind::Secret)
    });
    let mut result = json!({"call_id":uuid::Uuid::new_v4().to_string(),"input":input,
        "settings":settings});
    if !credentials.is_empty() {
        result["credentials"] = serde_json::to_value(credentials)?;
    }
    Ok(result)
}
/// Only host-recognized, non-secret diagnostics cross the host log/CLI boundary.
pub(super) fn safe_error(error: &Value) -> String {
    let data = &error["data"];
    let code = data["code"]
        .as_str()
        .filter(|code| {
            matches!(
                *code,
                "invalid_input"
                    | "permission_denied"
                    | "unsupported_version"
                    | "missing_capability"
                    | "runtime_unavailable"
                    | "rate_limited"
                    | "credential_expired"
                    | "conflict"
                    | "unavailable"
            )
        })
        .unwrap_or("plugin_error");
    let stage = match data["stage"].as_str() {
        Some(s @ ("prepare" | "commit" | "sync" | "handshake")) => Some(s),
        _ => None,
    };
    json!({"jsonrpc_code":error["code"].as_i64().unwrap_or(-32603),"code":code,"retryable":data["retryable"].as_bool().unwrap_or(false),
        "committed":data["committed"].as_bool(),"stage":stage}).to_string()
}
