use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Context;
use reqwest::Method;
use serde_json::{Value, json};

use super::{FrameworkModel, engine, native_http};
use crate::clients::IntegrationStatus;

const ENDPOINT: &str = "http://127.0.0.1:23001";
const DETAIL: &str = "Alma must be running. Only the owned provider and initial chat default are changed; disconnect removes only the owned provider and preserves unrelated settings and model choices.";

fn request(
    endpoint: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> anyhow::Result<Value> {
    native_http::request(method, &format!("{endpoint}{path}"), None, body).map_err(|error| {
        if native_http::unavailable(&error) {
            anyhow::anyhow!("Alma is not running; open Alma and retry")
        } else {
            error
        }
    })
}

fn providers(endpoint: &str) -> anyhow::Result<Vec<Value>> {
    request(endpoint, Method::GET, "/api/providers", None)?
        .as_array()
        .cloned()
        .context("invalid Alma provider list")
}

fn find_owned_provider(record: &Value, providers: &[Value]) -> anyhow::Result<Option<Value>> {
    let expected_id = record["provider_id"].as_str();
    let expected_name = record["name"].as_str();
    let matches: Vec<_> = providers
        .iter()
        .filter(|provider| {
            expected_id.is_some_and(|id| provider["id"].as_str() == Some(id))
                || expected_name.is_some_and(|name| provider["name"].as_str() == Some(name))
        })
        .collect();
    anyhow::ensure!(
        matches.len() <= 1,
        "Alma contains conflicting owned providers"
    );
    if let Some(provider) = matches.first()
        && let Some(id) = expected_id
    {
        anyhow::ensure!(
            provider["id"].as_str() == Some(id),
            "Alma owned provider identity changed"
        );
    }
    Ok(matches.into_iter().next().cloned())
}

fn model_ids(value: Option<&Value>) -> BTreeSet<&str> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| {
            model
                .as_str()
                .or_else(|| model.get("id").and_then(Value::as_str))
        })
        .collect()
}

fn provider_models(provider: &Value) -> BTreeSet<&str> {
    model_ids(provider.get("models"))
}

fn expected_models(record: &Value) -> BTreeSet<&str> {
    record["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn provider_targets_gateway(provider: &Value, record: &Value) -> bool {
    provider["baseURL"] == record["base"] && provider["type"] == "openai"
}

fn verify_owned_provider<'a>(
    provider: &'a Value,
    record: &Value,
    message: &str,
) -> anyhow::Result<&'a str> {
    let expected_id = record["provider_id"].as_str();
    anyhow::ensure!(
        provider["name"] == record["name"]
            && expected_id.is_none_or(|id| provider["id"].as_str() == Some(id))
            && provider_targets_gateway(provider, record),
        "{message}"
    );
    native_http::identifier(
        provider["id"]
            .as_str()
            .context("invalid Alma provider id")?,
    )
}

fn verified_owned_provider(
    endpoint: &str,
    record: &Value,
    expected_id: Option<&str>,
) -> anyhow::Result<(Vec<Value>, Option<Value>)> {
    let list = providers(endpoint)?;
    let provider = find_owned_provider(record, &list)?;
    if let Some(item) = provider.as_ref() {
        anyhow::ensure!(
            expected_id.is_none_or(|id| item["id"].as_str() == Some(id)),
            "Alma owned provider identity changed"
        );
    }
    Ok((list, provider))
}

fn prior_default_exists(
    value: &Value,
    providers: &[Value],
    deleting_provider_id: Option<&str>,
) -> bool {
    let Some((prior_provider_id, prior_model_id)) = value
        .as_str()
        .and_then(|model| model.split_once(':'))
        .filter(|(provider_id, model_id)| !provider_id.is_empty() && !model_id.is_empty())
    else {
        return true;
    };
    let Some(provider) = providers.iter().find(|provider| {
        let id = provider["id"].as_str();
        id == Some(prior_provider_id) && id != deleting_provider_id
    }) else {
        return false;
    };
    let listed = provider_models(provider);
    if !listed.is_empty() {
        return listed.contains(prior_model_id);
    }
    let available = model_ids(provider.get("availableModels"));
    if !available.is_empty() {
        return available.contains(prior_model_id);
    }
    true
}

fn mark_removing(manifest: &Path, record: &mut Value) -> anyhow::Result<()> {
    if record["phase"] != "removing" {
        record["phase"] = json!("removing");
        engine::write_record(manifest, record)?;
    }
    Ok(())
}

fn provider_matches_record(provider: &Value, record: &Value) -> bool {
    provider["name"] == record["name"]
        && provider_targets_gateway(provider, record)
        && provider["enabled"] == true
        && provider_models(provider) == expected_models(record)
}

fn selects_owned_provider(
    selected: Option<&Value>,
    record: &Value,
    provider_id: Option<&str>,
) -> bool {
    let Some(value) = selected else {
        return false;
    };
    if Some(value) == record.get("after_default") {
        return true;
    }
    provider_id.filter(|id| !id.is_empty()).is_some_and(|id| {
        value
            .as_str()
            .and_then(|model| model.strip_prefix(id))
            .is_some_and(|rest| rest.starts_with(':'))
    })
}

fn settings(endpoint: &str) -> anyhow::Result<Value> {
    let settings = request(endpoint, Method::GET, "/api/settings", None)?;
    anyhow::ensure!(
        settings.is_object()
            && settings
                .get("chat")
                .is_none_or(|chat| chat.is_null() || chat.is_object()),
        "invalid Alma settings; refusing to overwrite them"
    );
    Ok(settings)
}

fn set_default(
    settings: &mut Value,
    value: Option<&Value>,
    before_chat: Option<&Value>,
) -> anyhow::Result<()> {
    if !settings.get("chat").is_some_and(Value::is_object) {
        settings["chat"] = json!({});
    }
    let chat = settings["chat"]
        .as_object_mut()
        .context("invalid Alma chat settings")?;
    if let Some(value) = value {
        chat.insert("defaultModel".into(), value.clone());
    } else {
        chat.remove("defaultModel");
    }
    if chat.is_empty() && before_chat.is_none_or(Value::is_null) {
        if before_chat.is_some() {
            settings["chat"] = Value::Null;
        } else {
            settings
                .as_object_mut()
                .context("invalid Alma settings")?
                .remove("chat");
        }
    }
    Ok(())
}

pub(super) fn install(
    manifest: &Path,
    base: &str,
    key: &str,
    models: &[FrameworkModel],
) -> anyhow::Result<()> {
    install_at(manifest, ENDPOINT, (base, key), models)
}

fn install_at(
    manifest: &Path,
    endpoint: &str,
    binding: (&str, &str),
    models: &[FrameworkModel],
) -> anyhow::Result<()> {
    let first = models
        .first()
        .context("no selected models are available for Alma")?;
    let mut record = match engine::read_record(manifest)? {
        Some(record) => {
            anyhow::ensure!(
                record["endpoint"] == endpoint && record["base"] == format!("{}/v1", binding.0),
                "Alma binding changed; disconnect before reconnecting"
            );
            anyhow::ensure!(
                record["phase"] != "removing",
                "finish disconnecting the previous Alma integration first"
            );
            if record["phase"] == "managed" {
                let current_status = status_at(manifest)?;
                anyhow::ensure!(
                    current_status.state == "managed",
                    "{}",
                    current_status
                        .error
                        .as_deref()
                        .unwrap_or("Alma integration drifted")
                );
                return Ok(());
            }
            record
        }
        None => {
            let before = settings(endpoint)?;
            json!({"kind":"alma","phase":"preparing","endpoint":endpoint,
                "name":format!("codex-mixin-{}",uuid::Uuid::new_v4().simple()),"provider_id":null,
                "base":format!("{}/v1",binding.0),"before_chat":before.get("chat"),
                "had_chat":before.get("chat").is_some(),"had_default":before.pointer("/chat/defaultModel").is_some(),
                "before_default":before.pointer("/chat/defaultModel"),
                "models":models.iter().map(|model|&model.id).collect::<Vec<_>>()})
        }
    };
    engine::write_record(manifest, &record)?;
    let provider = find_owned_provider(&record, &providers(endpoint)?)?;
    let id = if let Some(provider) = provider {
        let id = verify_owned_provider(
            &provider,
            &record,
            "Alma owned provider was edited; disconnect before reconnecting",
        )?
        .to_owned();
        request(
            endpoint,
            Method::PUT,
            &format!("/api/providers/{id}"),
            Some(json!({"apiKey":binding.1})),
        )?;
        id
    } else {
        request(
            endpoint,
            Method::POST,
            "/api/providers",
            Some(json!({"name":record["name"],"type":"openai",
            "apiKey":binding.1,"baseURL":record["base"],"enabled":true})),
        )?;
        let created = find_owned_provider(&record, &providers(endpoint)?)?
            .context("Alma did not confirm provider creation")?;
        verify_owned_provider(
            &created,
            &record,
            "Alma created provider does not match the expected Codex Mixin binding",
        )?
        .to_owned()
    };
    record["provider_id"] = json!(id);
    record["after_default"] = json!(format!("{id}:{}", first.id));
    engine::write_record(manifest, &record)?;
    let available:Vec<_>=models.iter().map(|model|json!({"id":model.id,"name":model.name,"capabilityOverrides":{
        "reasoning":!model.efforts.is_empty(),"reasoningLevels":model.efforts,"vision":model.supports_image,
        "contextWindow":model.context_window,"maxOutputTokens":model.max_tokens}})).collect();
    request(
        endpoint,
        Method::PUT,
        &format!("/api/providers/{id}/models"),
        Some(json!({"models":record["models"],"availableModels":available})),
    )?;
    let mut current = settings(endpoint)?;
    anyhow::ensure!(
        current.pointer("/chat/defaultModel")
            == record
                .get("before_default")
                .filter(|_| record["had_default"] == true)
            || current.pointer("/chat/defaultModel") == record.get("after_default"),
        "Alma chat default changed during install"
    );
    set_default(
        &mut current,
        record.get("after_default"),
        record.get("before_chat"),
    )?;
    request(endpoint, Method::PUT, "/api/settings", Some(current))?;
    let confirmed_provider = find_owned_provider(&record, &providers(endpoint)?)?
        .is_some_and(|provider| provider_matches_record(&provider, &record));
    let confirmed_default =
        settings(endpoint)?.pointer("/chat/defaultModel") == record.get("after_default");
    anyhow::ensure!(
        confirmed_provider && confirmed_default,
        "Alma did not confirm the installed model"
    );
    record["phase"] = json!("managed");
    engine::write_record(manifest, &record)?;
    Ok(())
}

pub(super) fn status(manifest: &Path) -> anyhow::Result<IntegrationStatus> {
    status_at(manifest)
}

fn status_at(manifest: &Path) -> anyhow::Result<IntegrationStatus> {
    let Some(record) = engine::read_record(manifest)? else {
        return Ok(IntegrationStatus {
            state: "unmanaged",
            mode: Some("native_app"),
            detail: DETAIL,
            error: None,
        });
    };
    let endpoint = record["endpoint"]
        .as_str()
        .context("invalid Alma integration record")?;
    let provider = find_owned_provider(&record, &providers(endpoint)?)?;
    if record["phase"] == "removing" {
        return Ok(IntegrationStatus {
            state: "pending",
            mode: Some("native_app"),
            detail: DETAIL,
            error: Some(
                "Alma disconnect was interrupted; disconnect again to finish removing the managed provider."
                    .into(),
            ),
        });
    }
    if record["phase"] != "managed" {
        return Ok(IntegrationStatus {
            state: "pending",
            mode: Some("native_app"),
            detail: DETAIL,
            error: Some("Alma has not confirmed the owned provider, models and default.".into()),
        });
    }
    let error = match provider.as_ref() {
        None => Some(
            "The managed Codex Mixin provider is missing from Alma; disconnect to clear the stale record."
                .into(),
        ),
        Some(provider) if !provider_targets_gateway(provider, &record) => Some(
            "The Codex Mixin provider endpoint or type was edited in Alma. Reconnect will not overwrite it; disconnect leaves the edited provider in place and clears the integration record."
                .into(),
        ),
        Some(provider) if !provider_matches_record(provider, &record) => Some(
            "The Codex Mixin provider was edited in Alma. Reconnect will not overwrite it; disconnect removes only the managed provider and preserves other settings."
                .into(),
        ),
        Some(_) => None,
    };
    Ok(IntegrationStatus {
        state: if error.is_some() { "drift" } else { "managed" },
        mode: Some("native_app"),
        detail: DETAIL,
        error,
    })
}

pub(super) fn remove(manifest: &Path) -> anyhow::Result<()> {
    let Some(mut record) = engine::read_record(manifest)? else {
        return Ok(());
    };
    let endpoint = record["endpoint"]
        .as_str()
        .context("invalid Alma integration record")?
        .to_owned();
    let (_, provider) =
        verified_owned_provider(&endpoint, &record, record["provider_id"].as_str())?;
    let mut delete_provider = provider
        .as_ref()
        .is_some_and(|item| provider_targets_gateway(item, &record));
    let provider_id = record["provider_id"]
        .as_str()
        .or_else(|| provider.as_ref().and_then(|item| item["id"].as_str()))
        .map(str::to_owned);
    if delete_provider || provider.is_none() {
        let mut current = settings(&endpoint)?;
        let selected = current.pointer("/chat/defaultModel");
        // Only restore the saved default when disconnect is removing (or already
        // lost) the provider that chat.defaultModel still points to. Preserve
        // user choices on other providers and on a repurposed provider we keep.
        if selects_owned_provider(selected, &record, provider_id.as_deref()) {
            // Re-verify ownership after reading settings so a provider repurposed
            // concurrently before settings returned keeps both itself and its model.
            let (verified_providers, fresh) =
                verified_owned_provider(&endpoint, &record, provider_id.as_deref())?;
            delete_provider = fresh
                .as_ref()
                .is_some_and(|item| provider_targets_gateway(item, &record));
            if delete_provider || fresh.is_none() {
                let deleting_id = delete_provider.then_some(provider_id.as_deref()).flatten();
                let before = record
                    .get("before_default")
                    .filter(|_| record["had_default"] == true)
                    .filter(|value| prior_default_exists(value, &verified_providers, deleting_id));
                set_default(
                    &mut current,
                    before,
                    record
                        .get("before_chat")
                        .filter(|_| record["had_chat"] == true),
                )?;
                mark_removing(manifest, &mut record)?;
                request(&endpoint, Method::PUT, "/api/settings", Some(current))?;
            }
        }
    }
    if delete_provider {
        // Re-verify unique identity, endpoint and type right before DELETE so
        // a provider repurposed after the settings phase is preserved.
        let (_, fresh) = verified_owned_provider(&endpoint, &record, provider_id.as_deref())?;
        if let Some(fresh) = fresh
            && provider_targets_gateway(&fresh, &record)
        {
            let id =
                native_http::identifier(fresh["id"].as_str().context("invalid Alma provider id")?)?;
            mark_removing(manifest, &mut record)?;
            request(
                &endpoint,
                Method::DELETE,
                &format!("/api/providers/{id}"),
                None,
            )?;
        }
    }
    engine::remove_record(manifest)
}
