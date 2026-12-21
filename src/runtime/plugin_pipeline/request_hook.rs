//! Bounded Mixin 1.1 `gateway.on_request` dynamic request hook.
//!
//! Only accepted API 1.1 Node sidecar plugins that declared
//! `gateway.on_request@1`, the `before_request` hook stage and explicit
//! `read_body`/`mutate_body` permissions participate. The host sends the
//! canonical request body plus resolved provider and model ids. Headers, URLs
//! and credential material never cross this boundary, and only conversation
//! fields may be rewritten.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::error::GatewayError;
use crate::plugin::{HookStage, PluginRuntimeKind};
use crate::plugin_host::{LoadedPlugin, SHARED_SIDECAR_POOL};

const REQUEST_HOOK_TIMEOUT: Duration = Duration::from_secs(10);
/// The sidecar frame limit is 4 MiB including the JSON-RPC envelope, so the
/// request body sent to a hook stays below it.
const MAX_REQUEST_HOOK_BODY_BYTES: usize = 3 * 1024 * 1024;
/// Legacy handlers always keep this exact allowlist. Only onBegin and
/// onProvider can hold the separate model or parameter grants below.
const MUTABLE_FIELDS: [&str; 4] = ["input", "instructions", "messages", "system"];

pub(super) fn is_active(plugin: &LoadedPlugin) -> bool {
    plugin.record.enabled
        && plugin.manifest.schema_version == 2
        && plugin.manifest.runtime.kind == PluginRuntimeKind::NodeStdio
        && plugin.allows("gateway.on_request@1")
        && plugin
            .manifest
            .capabilities
            .hooks
            .contains(&HookStage::BeforeRequest)
        && plugin.manifest.permissions.read_body
        && plugin.manifest.permissions.mutate_body
}

pub(super) async fn apply(
    root: &Path,
    hooks: &[LoadedPlugin],
    provider_id: &str,
    model_id: &str,
    body: &mut Value,
) -> Result<(), GatewayError> {
    for plugin in hooks {
        let plugin_id = plugin.manifest.id.as_str();
        ensure_body_size(body)?;
        let input = json!({
            "body": &*body,
            "provider_id": provider_id,
            "model_id": model_id,
        });
        let reply = SHARED_SIDECAR_POOL
            .call_plugin_with_timeout(
                root,
                plugin,
                "gateway.on_request",
                input,
                REQUEST_HOOK_TIMEOUT,
            )
            .await
            .map_err(|error| {
                tracing::warn!(
                    plugin_id = %plugin_id,
                    error = %error,
                    "gateway.on_request hook failed"
                );
                GatewayError::Upstream(format!("plugin `{plugin_id}` request hook failed"))
            })?;
        apply_reply(plugin, "gateway.on_request", body, &reply)?;
    }
    Ok(())
}

pub(super) fn ensure_body_size(body: &Value) -> Result<(), GatewayError> {
    let bytes = serde_json::to_vec(body).map_err(|_| {
        GatewayError::BadRequest("gateway.on_request body is not serializable".into())
    })?;
    if bytes.len() > MAX_REQUEST_HOOK_BODY_BYTES {
        return Err(GatewayError::BadRequest(
            "gateway.on_request request body exceeds the plugin hook size limit".into(),
        ));
    }
    Ok(())
}

pub(super) fn apply_reply(
    plugin: &LoadedPlugin,
    method: &str,
    body: &mut Value,
    reply: &Value,
) -> Result<(), GatewayError> {
    let plugin_id = &plugin.manifest.id;
    let Some(fields) = reply.as_object() else {
        return Err(invalid_response(plugin_id));
    };
    match fields.get("deny") {
        None | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => {
            return Err(GatewayError::Forbidden(format!(
                "request denied by plugin `{plugin_id}`"
            )));
        }
        Some(_) => return Err(invalid_response(plugin_id)),
    }
    let Some(candidate) = fields.get("body").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let Some(candidate_fields) = candidate.as_object() else {
        return Err(invalid_response(plugin_id));
    };
    let Some(current_fields) = body.as_object() else {
        return Err(invalid_response(plugin_id));
    };
    let model = method == "gateway.on_begin" && plugin.allows("gateway.model_map@1");
    let options = matches!(method, "gateway.on_begin" | "gateway.on_provider")
        && plugin.allows("gateway.request_options@1");
    for key in current_fields.keys().chain(
        candidate_fields
            .keys()
            .filter(|key| !current_fields.contains_key(*key)),
    ) {
        let old = current_fields.get(key);
        let new = candidate_fields.get(key);
        if MUTABLE_FIELDS.contains(&key.as_str()) || old == new {
            continue;
        }
        let mapped = model
            && key == "model"
            && new
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty() && !id.chars().any(char::is_control));
        if !(mapped || options && valid_option(key, old, new)) {
            return Err(forbidden_field(plugin_id));
        }
    }
    if let Some(input) = candidate_fields.get("input")
        && !(input.is_string() || input.is_array() || input.is_null())
    {
        return Err(invalid_response(plugin_id));
    }
    if let Some(instructions) = candidate_fields.get("instructions")
        && !(instructions.is_string() || instructions.is_null())
    {
        return Err(invalid_response(plugin_id));
    }
    if let Some(messages) = candidate_fields.get("messages")
        && !(messages.is_array() || messages.is_null())
    {
        return Err(invalid_response(plugin_id));
    }
    if let Some(system) = candidate_fields.get("system")
        && !(system.is_string() || system.is_array() || system.is_null())
    {
        return Err(invalid_response(plugin_id));
    }
    let replacement_size = serde_json::to_vec(candidate)
        .map_err(|_| invalid_response(plugin_id))?
        .len();
    if replacement_size > MAX_REQUEST_HOOK_BODY_BYTES {
        return Err(GatewayError::BadRequest(
            "gateway.on_request replacement body exceeds the plugin hook size limit".into(),
        ));
    }
    *body = candidate.clone();
    Ok(())
}

// Sampling and token controls are still subject to the selected model's
// protocol limits. No credential, network, session or tool identity changes.
fn valid_option(key: &str, old: Option<&Value>, new: Option<&Value>) -> bool {
    match key {
        "temperature" => new.is_none_or(|v| v.as_f64().is_some_and(|n| (0.0..=2.0).contains(&n))),
        "top_p" => new.is_none_or(|v| v.as_f64().is_some_and(|n| (0.0..=1.0).contains(&n))),
        "max_output_tokens" | "top_k" => new.is_none_or(|v| {
            v.as_u64()
                .is_some_and(|n| n > 0 && u32::try_from(n).is_ok())
        }),
        "parallel_tool_calls" => new.is_none_or(Value::is_boolean),
        "service_tier" => new.is_none_or(|v| {
            matches!(
                v.as_str(),
                Some("auto" | "default" | "priority" | "flex" | "ultrafast" | "scale")
            )
        }),
        "reasoning" => new.is_none_or(|v| {
            v.as_object().is_some_and(|fields| {
                fields.iter().all(|(field, value)| match field.as_str() {
                    "effort" => matches!(
                        value.as_str(),
                        Some("none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
                    ),
                    "summary" => matches!(value.as_str(), Some("auto" | "concise" | "detailed")),
                    _ => false,
                })
            })
        }),
        "tools" => old.zip(new).is_some_and(|(before, after)| {
            before.is_array() && normalized_required_arrays(before, after)
        }),
        _ => false,
    }
}

// Some relays require an explicit empty required array even on zero-argument
// tools. This change must not add tools, rename them or relax requirements.
fn normalized_required_arrays(before: &Value, after: &Value) -> bool {
    match (before, after) {
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(x, y)| normalized_required_arrays(x, y))
        }
        (Value::Object(left), Value::Object(right)) => {
            let extra = !left.contains_key("required")
                && before["type"] == "object"
                && before["properties"].is_object()
                && after["required"].as_array().is_some_and(Vec::is_empty);
            right.len() == left.len() + usize::from(extra)
                && left.iter().all(|(key, value)| {
                    right
                        .get(key)
                        .is_some_and(|v| normalized_required_arrays(value, v))
                })
        }
        _ => before == after,
    }
}

fn invalid_response(plugin_id: &str) -> GatewayError {
    GatewayError::BadRequest(format!(
        "plugin `{plugin_id}` gateway.on_request hook returned an invalid response"
    ))
}

fn forbidden_field(plugin_id: &str) -> GatewayError {
    GatewayError::BadRequest(format!(
        "plugin `{plugin_id}` gateway.on_request hook attempted to modify a forbidden request field"
    ))
}
