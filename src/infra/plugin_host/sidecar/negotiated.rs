//! Plugin API 1.0 and 1.1 negotiation; the legacy first frame and secret envelope are unchanged.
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
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
pub(super) const MAX_IN_FLIGHT: usize = 16;
pub(super) const MAX_REVERSE_IN_FLIGHT: usize = 4;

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
        activation.accepted = handshake(&handle, &plugin, migration.is_some()).await?;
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
                None,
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
    migrating: bool,
) -> anyhow::Result<BTreeSet<String>> {
    let a = plugin.activation()?;
    let mut params = json!({"api":a.api,"offered":a.offered,
        "grants":{"upstream_origins":a.upstream_origins,"auth_origins":a.auth_origins,"credentials":a.credentials},"limits":{"max_frame_bytes":MAX_LINE_BYTES,"max_in_flight":MAX_IN_FLIGHT}});
    if a.api.minor >= 1 {
        // Only host services this build actually implements are advertised; 1.0 keeps the old shape.
        params["host_methods"] = json!(crate::plugin::negotiation::host_methods(&a.offered));
    }
    let reply = handle
        .call("plugin.handshake", params, DEFAULT_RPC_TIMEOUT, None)
        .await?;
    a.accept(
        &plugin.manifest,
        serde_json::from_value::<HandshakeReply>(reply).context("invalid plugin handshake")?,
        migrating,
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
        "gateway.on_request" => "gateway.on_request@1",
        "extension.attempt" => "observe.attempt@1",
        "extension.turn" => "observe.turn@1",
        "extension.tick" => "task.interval@1",
        _ => anyhow::bail!("unsupported v2 method: {method}"),
    })
}
pub(super) fn scope(method: &str, input: &Value) -> anyhow::Result<String> {
    if method == "action.run" {
        Ok(format!(
            "action.run/{}",
            input["action_id"].as_str().context("missing action id")?
        ))
    } else {
        Ok(method.to_string())
    }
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
    let scope = scope(method, &input)?;
    let mut keys = p.credential_keys(&scope)?;
    if matches!(method, "auth.complete" | "gateway.on_request") {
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
        result["credentials"] = serde_json::to_value(&credentials)?;
    }
    // API 1.1 additions; 1.0 keeps the original envelope shape.
    if method != "gateway.on_request"
        && let Ok(a) = p.activation()
        && a.api.minor >= 1
    {
        // Scope mixin.option(provider, key) to the local upstream provider id.
        if let Some(provider) = &p.manifest.capabilities.provider {
            result["provider_id"] = json!(provider.provider_id);
        }
        if let Some((key, account)) = session_projection(p, method, &credentials) {
            result["auth_key"] = json!(key);
            result["account_ref"] = json!(account);
        }
    }
    Ok(result)
}
/// Only an already-granted credential that the host itself resolved through
/// `provider.credential_purpose` may be named as the current session. The name is
/// already in the envelope, so this only tells the plugin which of its granted keys
/// is the selected slot. When more than one credential is present the plugin may pick
/// a static key for the request (e.g. an API key for a work account), so neither
/// field is projected.
fn session_projection(
    p: &LoadedPlugin,
    method: &str,
    credentials: &BTreeMap<String, String>,
) -> Option<(String, String)> {
    let purpose = p
        .manifest
        .capabilities
        .provider
        .as_ref()?
        .credential_purpose
        .as_deref()?;
    // With provider.selected_credential@1 the plugin reports which credential a
    // prepared request used only in its response, so before the call there is no
    // way to know whether the session slot rather than a static key is active.
    if method == "provider.prepare_request" && p.allows("provider.selected_credential@1") {
        return None;
    }
    // Fails when the selector setting is missing or not one of its declared options.
    let key = p.credential_key(purpose).ok()?;
    if credentials.len() != 1 {
        return None;
    }
    let value = credentials.get(&key)?;
    if value.is_empty() {
        return None;
    }
    let activation = p.activation().ok()?;
    Some((key.clone(), account_ref(&p.manifest.id, activation, &key)))
}
/// Opaque identifier for the current slot of this local install. It identifies a
/// credential slot under one installation revision, never a user account or the
/// person signed in; the same person on two slots yields two distinct refs. The
/// digest is not derived from the secret value and hides the slot name itself.
fn account_ref(plugin_id: &str, activation: &Activation, slot: &str) -> String {
    // Domain separator prevents the digest from colliding with other host id spaces.
    const DOMAIN: &str = "mixin.account";
    // 128 bits of hex digest is plenty for an opaque local reference.
    const HEX_LEN: usize = 32;
    let digest = crate::plugin_host::sha256_hex(
        format!(
            "{DOMAIN}\0{plugin_id}\0{}\0{slot}",
            activation.install_revision
        )
        .as_bytes(),
    );
    format!("acct_{}", &digest[..HEX_LEN])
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
                    | "call_expired"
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
