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
            tools_http_access: crate::plugin_host::tools::HttpAccess::Off,
            tools_http_daily_calls: None,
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
    let supports_cancel = a.api.minor >= 1 && reply["supports_cancel"] == true;
    let accepted = a.accept(
        &plugin.manifest,
        serde_json::from_value::<HandshakeReply>(reply).context("invalid plugin handshake")?,
        migrating,
    )?;
    handle
        .supports_cancel
        .store(supports_cancel, std::sync::atomic::Ordering::Release);
    Ok(accepted)
}
pub(super) fn authorize(p: &LoadedPlugin, method: &str) -> anyhow::Result<()> {
    let grant = crate::plugin::negotiation::callbacks()
        .find_map(|(name, grant)| (name == method).then_some(grant))
        .with_context(|| format!("unsupported v2 method: {method}"))?;
    p.activation()?.permits(grant)
}
pub(super) fn scope(method: &str, input: &Value) -> anyhow::Result<String> {
    if method == "auth.refresh" && input["checkin_account_ref"].is_string() {
        Ok("auth.refresh/checkin".into())
    } else if pooled_account(method, input).is_some() {
        Ok(format!("{method}/seat"))
    } else if method == "action.run" {
        Ok(format!(
            "action.run/{}",
            input["action_id"].as_str().context("missing action id")?
        ))
    } else if matches!(method, "auth.checkin" | "auth.calls" | "auth.action") {
        Ok(format!(
            "{method}/{}",
            input["purpose"]
                .as_str()
                .context("missing account credential purpose")?
        ))
    } else {
        Ok(method.to_string())
    }
}

fn pooled_account<'a>(method: &str, input: &'a Value) -> Option<&'a str> {
    matches!(
        method,
        "provider.prepare_request" | "provider.fetch" | "auth.refresh"
    )
    .then(|| input["account_ref"].as_str())
    .flatten()
}

pub(super) fn envelope(
    root: &Path,
    p: &LoadedPlugin,
    method: &str,
    mut input: Value,
) -> anyhow::Result<Value> {
    let is_checkin = method == "auth.checkin";
    let is_account_call = matches!(method, "auth.checkin" | "auth.calls" | "auth.action");
    let _checkin_guard = if is_checkin {
        let guard = p.effect_guard(root)?;
        anyhow::ensure!(
            crate::plugin_host::load_state(root)?
                .plugins
                .get(&p.manifest.id)
                .is_some_and(|record| record.settings == p.record.settings)
                && effective_settings(&p.manifest, &p.record.settings)
                    .get("auto_checkin")
                    .and_then(Value::as_bool)
                    == Some(true),
            "check-in is disabled or its settings changed"
        );
        Some(guard)
    } else {
        None
    };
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
    let seat = pooled_account(method, &input)
        .map(|account| crate::plugin_host::store::resolve_seat(root, p, method, account))
        .transpose()?;
    let scope = scope(method, &input)?;
    let scoped_checkin_refresh =
        method == "auth.refresh" && input["checkin_account_ref"].is_string();
    let mut keys = p.credential_keys(
        if is_account_call || seat.is_some() || scoped_checkin_refresh {
            method
        } else {
            &scope
        },
    )?;
    if matches!(
        method,
        "auth.complete"
            | "auth.callback"
            | "auth.import"
            | "auth.actions"
            | "auth.cli_installed"
            | "auth.cli_install"
            | "privacy.detect"
    ) || method.starts_with("gateway.")
        || method.starts_with("agent.")
    {
        keys.clear();
    }
    if method == "auth.refresh" || is_account_call {
        keys.retain(|key| input["purpose"].as_str() == Some(key.as_str()));
    }
    if is_account_call {
        anyhow::ensure!(
            keys.len() == 1,
            "permission_denied: account operation credential"
        );
    }
    let account_snapshot = if is_account_call || scoped_checkin_refresh {
        let key = keys.first().context("account credential is unavailable")?;
        Some(crate::plugin_host::store::credential_snapshot(
            root,
            &p.manifest.id,
            key,
        )?)
    } else {
        None
    };
    let scoped_session = if p.allows("host.reports.accounts@1") {
        p.manifest
            .capabilities
            .provider
            .as_ref()
            .and_then(|provider| provider.credential_purpose.as_deref())
            .map(|purpose| p.credential_key(purpose))
            .transpose()?
            .filter(|key| {
                keys.contains(key)
                    && p.credential_keys("host.reports.accounts")
                        .is_ok_and(|keys| keys.contains(key))
            })
            .map(|key| {
                let snapshot =
                    crate::plugin_host::store::credential_snapshot(root, &p.manifest.id, &key)?;
                anyhow::Ok((key, snapshot))
            })
            .transpose()?
    } else {
        None
    };
    let credentials = if let Some(seat) = &seat {
        anyhow::ensure!(
            keys.contains(&seat.key),
            "permission_denied: credential not granted to seat"
        );
        if method == "auth.refresh" {
            anyhow::ensure!(
                input["credential_revision"] == json!(seat.snapshot.revision),
                "conflict: account seat changed before refresh"
            );
        }
        BTreeMap::from([(seat.key.clone(), seat.value.clone())])
    } else if keys.is_empty() {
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
    if !method.starts_with("gateway.")
        && let Ok(a) = p.activation()
        && a.api.minor >= 1
    {
        // Scope mixin.option(provider, key) to the local upstream provider id.
        if let Some(provider) = &p.manifest.capabilities.provider {
            result["provider_id"] = json!(provider.provider_id);
        }
        if let Some(seat) = seat {
            result["auth_key"] = json!(seat.key);
            result["account_ref"] = result["input"]["account_ref"].clone();
        } else if let Some(expected) = account_snapshot {
            let (key, _) = credentials
                .first_key_value()
                .filter(|(_, value)| !value.trim().is_empty())
                .context("account credential is unavailable")?;
            let snapshot =
                crate::plugin_host::store::credential_snapshot(root, &p.manifest.id, key)?;
            anyhow::ensure!(
                snapshot.revision == expected.revision,
                "account credential changed"
            );
            let account_ref =
                crate::plugin_host::store::checkin_account_ref(&p.manifest.id, key, &snapshot);
            let requested = if scoped_checkin_refresh {
                "checkin_account_ref"
            } else {
                "account_ref"
            };
            anyhow::ensure!(
                method == "auth.calls" || result["input"][requested] == account_ref,
                "active account changed"
            );
            if is_checkin {
                use crate::plugin_host::account_checkins::{
                    Controls, controls_path, day_and_gate, read,
                };
                let controls: Controls = read(&controls_path(root, &p.manifest.id))?;
                anyhow::ensure!(
                    day_and_gate(crate::plugin_host::now_ms(), &controls)?.1
                        && !controls.disabled_accounts.contains(&account_ref),
                    "check-in is paused"
                );
            }
            result["auth_key"] = json!(key);
            result["account_ref"] = json!(account_ref);
        } else if let Some((key, account)) =
            session_projection(root, p, method, &credentials, scoped_session)
        {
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
    root: &Path,
    p: &LoadedPlugin,
    method: &str,
    credentials: &BTreeMap<String, String>,
    scoped_session: Option<(String, crate::plugin_host::store::CredentialSnapshot)>,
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
    let account = if let Some((scoped_key, observed)) = scoped_session {
        if scoped_key != key {
            return None;
        }
        let snapshot =
            crate::plugin_host::store::credential_snapshot(root, &p.manifest.id, &key).ok()?;
        if observed.revision != snapshot.revision {
            return None;
        }
        crate::plugin_host::store::checkin_account_ref(&p.manifest.id, &key, &snapshot)
    } else {
        account_ref(&p.manifest.id, activation, &key)
    };
    Some((key, account))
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
