use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use crate::config::GatewayConfig;
use crate::protocol::model_reasoning::resolve_model_reasoning;

use super::{
    CUSTOM_MODEL_MARKER, FALLBACK_BASE_INSTRUCTIONS, SUPPORTS_THINKING_MARKER,
    UPSTREAM_MODEL_MARKER,
};

pub fn refresh_managed_oauth_catalog(
    official_catalog: &Value,
    managed_catalog: &Value,
) -> anyhow::Result<Value> {
    let mut refreshed = official_catalog
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("official Codex catalog must be an object"))?;
    let mut models = official_catalog
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("official Codex catalog has no models array"))?
        .clone();
    let managed_models = managed_catalog
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("managed Codex catalog has no models array"))?;
    let official_context_windows = models
        .iter()
        .filter_map(|model| {
            Some((
                model.get("slug")?.as_str()?.to_owned(),
                model_context_window(model)?,
            ))
        })
        .collect::<HashMap<_, _>>();
    let mut slugs = std::collections::HashSet::with_capacity(models.len() + managed_models.len());
    for model in &models {
        let slug = model
            .get("slug")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("official Codex model is missing slug"))?;
        if !slugs.insert(slug.to_owned()) {
            anyhow::bail!("duplicate model slug in official Codex catalog: {slug}");
        }
    }

    for model in managed_models
        .iter()
        .filter(|model| is_managed_custom_model(model))
    {
        let mut model = model.clone();
        remove_official_lifecycle_metadata(&mut model);
        let slug = model
            .get("slug")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("custom model is missing slug"))?
            .to_owned();
        if !slugs.insert(slug.clone()) {
            anyhow::bail!("custom model slug collides with existing catalog: {slug}");
        }
        let reasoning_model_id = model
            .get(UPSTREAM_MODEL_MARKER)
            .and_then(Value::as_str)
            .unwrap_or(&slug)
            .to_owned();
        let advertised_support = model.get(SUPPORTS_THINKING_MARKER).and_then(Value::as_bool);
        apply_model_reasoning_capabilities(
            &mut model,
            &reasoning_model_id,
            advertised_support,
            Some(official_catalog),
        );
        let route = super::is_virtual_route(&slug);
        let supports_search_tool = (!route
            && crate::protocol::gemini::is_gemini_model(&reasoning_model_id))
            || model
                .get("supports_search_tool")
                .and_then(Value::as_bool)
                .unwrap_or(!route);
        model["supports_search_tool"] = json!(supports_search_tool);
        clamp_managed_gpt_context(&mut model, &official_context_windows);
        enable_fast_service_tier(&mut model);
        models.push(model);
    }
    for model in &mut models {
        ensure_instruction_fields(model);
    }

    refreshed.insert("models".to_owned(), Value::Array(models));
    Ok(Value::Object(refreshed))
}

pub fn apply_official_context_overrides(
    catalog: &mut Value,
    overrides: &BTreeMap<String, u64>,
) -> anyhow::Result<()> {
    if overrides.is_empty() {
        return Ok(());
    }
    let models = catalog
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| anyhow::anyhow!("official Codex catalog has no models array"))?;
    for model in models {
        let Some(slug) = model.get("slug").and_then(Value::as_str) else {
            continue;
        };
        let Some(&context_window) = overrides.get(slug) else {
            continue;
        };
        let maximum = model
            .get("max_context_window")
            .and_then(Value::as_u64)
            .or_else(|| model.get("context_window").and_then(Value::as_u64))
            .ok_or_else(|| anyhow::anyhow!("official model {slug} has no context window"))?;
        anyhow::ensure!(
            context_window > 0 && context_window <= maximum,
            "official model {slug} context window must be between 1 and {maximum}"
        );
        model["context_window"] = json!(context_window);
    }
    Ok(())
}

/// Migrate catalog metadata without loading or interpreting a gateway config.
/// This preserves the original behavior for callers of the one-argument API.
pub fn migrate_managed_model_metadata(catalog: &mut Value) -> anyhow::Result<bool> {
    migrate_managed_models(catalog, |model| Ok(enable_gemini_tool_search(model, true)))
}

/// Also refresh client tool-discovery hints using the supplied route selection.
pub fn migrate_managed_model_metadata_with_config(
    catalog: &mut Value,
    config: &GatewayConfig,
) -> anyhow::Result<bool> {
    // A static provider can go through an upgrade without a catalog rebuild.
    // Re-evaluate both positive and negative route hints from the current
    // selection before an optional OAuth template refresh copies these rows.
    let mut members = None;
    migrate_managed_models(catalog, |model| {
        let Some(slug) = model
            .get("slug")
            .and_then(Value::as_str)
            .filter(|slug| super::is_virtual_route(slug))
        else {
            return Ok(enable_gemini_tool_search(model, false));
        };
        if members.is_none() {
            members = Some(super::client_search::ClientSearchMembers::from_config(
                config,
            )?);
        }
        let supported = members
            .as_ref()
            .is_some_and(|m| m.supports_route(config, slug));
        if model["supports_search_tool"].as_bool() == Some(supported) {
            return Ok(false);
        }
        model["supports_search_tool"] = json!(supported);
        Ok(true)
    })
}

fn migrate_managed_models(
    catalog: &mut Value,
    mut migrate_search: impl FnMut(&mut Value) -> anyhow::Result<bool>,
) -> anyhow::Result<bool> {
    let models = catalog
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| anyhow::anyhow!("managed Codex catalog has no models array"))?;
    let mut changed = false;
    for model in models
        .iter_mut()
        .filter(|model| is_managed_custom_model(model))
    {
        changed |= remove_official_lifecycle_metadata(model);
        changed |= migrate_search(model)?;
    }
    Ok(changed)
}

fn enable_gemini_tool_search(model: &mut Value, legacy_route_names: bool) -> bool {
    let model_id = model
        .get(UPSTREAM_MODEL_MARKER)
        .and_then(Value::as_str)
        .or_else(|| model.get("slug").and_then(Value::as_str))
        .unwrap_or_default();
    if (!legacy_route_names && super::is_virtual_route(model_id))
        || !crate::protocol::gemini::is_gemini_model(model_id)
    {
        return false;
    }
    if model.get("supports_search_tool").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    model["supports_search_tool"] = json!(true);
    true
}

pub(super) fn remove_official_lifecycle_metadata(model: &mut Value) -> bool {
    let Some(model) = model.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    for field in [
        "upgrade",
        "availability_nux",
        "retirement_at",
        "migration_markdown",
    ] {
        changed |= model.remove(field).is_some();
    }
    changed
}

pub(super) fn enable_fast_service_tier(model: &mut Value) {
    model["additional_speed_tiers"] = json!(["fast"]);
    model["service_tiers"] = json!([{
        "id": "priority",
        "name": "Fast",
        "description": "Requests faster processing when the upstream provider supports it"
    }]);
}

// Keep the selectable level, turn budget and mode instructions from one source.
struct PersistentCapability<'a> {
    level: &'a Value,
    budget: &'a Value,
    instructions: Option<&'a Value>,
}

fn persistent_capability<'a>(
    catalog: &'a Value,
    model_id: &str,
) -> Option<PersistentCapability<'a>> {
    let official = catalog.get("models")?.as_array()?.iter().find(|model| {
        model["slug"].as_str() == Some(model_id)
            && !super::official_models::is_managed_catalog_model(model)
    })?;
    let level = official
        .get("supported_reasoning_levels")?
        .as_array()?
        .iter()
        .find(|level| level["effort"] == "persistent" && level["description"].is_string())?;
    let messages = official.get("model_messages")?;
    let budget = messages.get("persistent_turn_budget")?;
    // Missing, null and zero all mean a fixed deadline in Codex.
    if !budget["refresh_interval_seconds"].is_null() {
        u32::try_from(budget["refresh_interval_seconds"].as_u64()?).ok()?;
    }
    if u32::try_from(budget["budget_seconds"].as_u64()?).ok()? == 0
        || budget["instructions"].as_str()?.trim().is_empty()
        || budget["deadline_template"].as_str()?.trim().is_empty()
    {
        return None;
    }
    let instructions = messages.get("persistent_instructions");
    if instructions.is_some_and(|v| !v.is_string() && !v.is_null()) {
        return None;
    }
    Some(PersistentCapability {
        level,
        budget,
        instructions,
    })
}

pub(super) fn apply_model_reasoning_capabilities(
    model: &mut Value,
    model_id: &str,
    advertised_support: Option<bool>,
    catalog: Option<&Value>,
) {
    if let Some(messages) = model
        .get_mut("model_messages")
        .and_then(Value::as_object_mut)
    {
        messages.remove("persistent_turn_budget");
        messages.remove("persistent_instructions");
    }
    let persistent = catalog
        .filter(|_| advertised_support != Some(false) && is_gpt_model(model_id))
        .and_then(|catalog| persistent_capability(catalog, model_id));
    if let Some(capability) = &persistent {
        ensure_instruction_fields(model);
        let messages = &mut model["model_messages"];
        messages["persistent_turn_budget"] = capability.budget.clone();
        if let Some(instructions) = capability.instructions {
            messages["persistent_instructions"] = instructions.clone();
        }
    }
    let model = model
        .as_object_mut()
        .expect("Codex catalog model must be an object");
    let Some(capabilities) = resolve_model_reasoning(model_id, advertised_support) else {
        model.remove("default_reasoning_level");
        model.remove("supported_reasoning_levels");
        model.remove("multi_agent_version");
        return;
    };
    model.insert(
        "default_reasoning_level".to_owned(),
        json!(capabilities.default_effort),
    );
    model.insert(
        "supported_reasoning_levels".to_owned(),
        Value::Array(
            capabilities
                .supported_levels
                .iter()
                .map(|level| {
                    json!({
                        "effort": level.effort,
                        "description": level.description,
                    })
                })
                .chain(persistent.map(|capability| capability.level.clone()))
                .collect(),
        ),
    );
    match capabilities.multi_agent_version {
        Some(version) => {
            model.insert("multi_agent_version".to_owned(), json!(version));
        }
        None => {
            model.remove("multi_agent_version");
        }
    }
}

pub(super) fn ensure_instruction_fields(model: &mut Value) {
    if model.get("base_instructions").is_none() {
        model["base_instructions"] = json!(FALLBACK_BASE_INSTRUCTIONS);
    }
    if model
        .pointer("/model_messages/instructions_template")
        .is_none()
    {
        model["model_messages"] = json!({
            "instructions_template": FALLBACK_BASE_INSTRUCTIONS
        });
    }
}

fn model_context_window(model: &Value) -> Option<u64> {
    model
        .get("context_window")
        .and_then(Value::as_u64)
        .or_else(|| model.get("max_context_window").and_then(Value::as_u64))
}

fn clamp_managed_gpt_context(model: &mut Value, official_context_windows: &HashMap<String, u64>) {
    let Some(upstream_model) = model
        .get(UPSTREAM_MODEL_MARKER)
        .and_then(Value::as_str)
        .filter(|model| is_gpt_model(model))
    else {
        return;
    };
    let Some(official_context_window) = official_context_windows.get(upstream_model).copied()
    else {
        return;
    };
    // Preserve provider-advertised context windows. Only fill missing GPT windows from
    // the official catalog entry with the same bare upstream id.
    if model_context_window(model).is_some() {
        return;
    }
    model["context_window"] = json!(official_context_window);
    model["max_context_window"] = json!(official_context_window);
}

pub(super) fn is_managed_custom_model(model: &Value) -> bool {
    model.get(CUSTOM_MODEL_MARKER).and_then(Value::as_bool) == Some(true)
        || model
            .get("description")
            .and_then(Value::as_str)
            .is_some_and(|description| {
                description.starts_with("Custom upstream model exposed through codex-")
            })
}

fn is_gpt_model(model: &str) -> bool {
    model.to_ascii_lowercase().starts_with("gpt-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_managed_model_metadata_enables_tool_search_for_gemini_only() {
        let mut catalog = json!({
            "models": [
                {
                    "slug": "Gemini 4 Hydrogen-baidu-oneapi",
                    CUSTOM_MODEL_MARKER: true,
                    UPSTREAM_MODEL_MARKER: "Gemini 4 Hydrogen",
                    "supports_search_tool": false
                },
                {
                    "slug": "Claude Sonnet 4.5-baidu-oneapi",
                    CUSTOM_MODEL_MARKER: true,
                    UPSTREAM_MODEL_MARKER: "claude-sonnet-4-5",
                    "supports_search_tool": false
                }
            ]
        });

        let changed = migrate_managed_model_metadata(&mut catalog).expect("migrate metadata");
        assert!(changed);
        assert_eq!(catalog["models"][0]["supports_search_tool"], json!(true));
        assert_eq!(catalog["models"][1]["supports_search_tool"], json!(false));

        let changed_again =
            migrate_managed_model_metadata(&mut catalog).expect("idempotent migrate");
        assert!(!changed_again);
    }

    #[test]
    fn legacy_migration_keeps_its_catalog_only_contract() {
        let ordinary_route = json!({
            "slug": "auto/books", CUSTOM_MODEL_MARKER: true, "supports_search_tool": true
        });
        let unmanaged = json!({
            "slug": "Gemini-unmanaged", "upgrade": "personal", "supports_search_tool": false
        });
        let legacy = json!({
            "slug": "auto/gemini-route", CUSTOM_MODEL_MARKER: true, "supports_search_tool": false
        });
        let mut catalog = json!({"models": [
            ordinary_route, unmanaged, legacy,
            {"slug":"gemini", CUSTOM_MODEL_MARKER:true, "upgrade":"old"}
        ]});
        assert!(migrate_managed_model_metadata(&mut catalog).unwrap());
        assert_eq!(catalog["models"][0], ordinary_route);
        assert_eq!(catalog["models"][1], unmanaged);
        // Existing library callers still get the historical name hint.
        assert_eq!(catalog["models"][2]["supports_search_tool"], true);
        assert_eq!(catalog["models"][3]["supports_search_tool"], true);
        assert!(catalog["models"][3].get("upgrade").is_none());
        assert!(!migrate_managed_model_metadata(&mut catalog).unwrap());
        assert!(
            migrate_managed_model_metadata(&mut json!({"models": []}))
                .is_ok_and(|changed| !changed)
        );
        assert!(migrate_managed_model_metadata(&mut json!({})).is_err());
    }
}
