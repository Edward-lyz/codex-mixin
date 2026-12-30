use std::time::Duration;

use crate::config::load_stored_config;
use crate::error::ErrorReason;
use crate::provider::{ProviderQuotaParser, ProviderRegistry, fetch_provider_quota_usage};
use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};

mod opencode_go;
use opencode_go::{
    OPENCODE_GO_DASHBOARD_BASE, fetch_opencode_go_quota_results, official_quota_rows,
};

/// A paired computer reads the exact running generation. Do not follow
/// another remote or forward vendor responses, login errors or plugin data.
pub fn published(
    config: std::sync::Arc<crate::config::GatewayConfig>,
) -> futures_util::future::BoxFuture<'static, anyhow::Result<Vec<Value>>> {
    Box::pin(async move {
        let providers = config
            .providers
            .iter()
            .filter(|p| p.enabled && !p.is_remote_mixin())
            .cloned()
            .collect::<Vec<_>>();
        if providers.is_empty() && config.default_openai_provider().is_none() {
            return Ok(Vec::new());
        }
        let mut rows = collect(providers, Some(&config), None).await?;
        let fetched_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        for row in &mut rows {
            let object = row
                .as_object_mut()
                .ok_or_else(|| anyhow::anyhow!("invalid quota row"))?;
            let sessions = object.remove("sessions").and_then(|value| {
                serde_json::from_value::<crate::plugin::contract::QuotaWindowSessions>(value).ok()
            });
            object.retain(|key, value| {
                !value.is_array()
                    && !value.is_object()
                    && matches!(
                        key.as_str(),
                        "provider_id"
                            | "provider_display_name"
                            | "quota_id"
                            | "label"
                            | "kind"
                            | "balance"
                            | "unit"
                            | "currency"
                            | "used"
                            | "remaining"
                            | "limit"
                            | "value"
                            | "window_seconds"
                            | "reset_at"
                            | "stale_at"
                            | "marker"
                            | "credits"
                            | "free"
                            | "runs_out"
                            | "runs_out_at"
                            | "outlasts"
                            | "error"
                    )
            });
            if let Some(sessions) = sessions {
                row["sessions"] = json!(sessions);
            }
            if row["provider_id"] == "official"
                && let Some(default) = config.default_openai_provider()
            {
                row["provider_id"] = json!(default.id);
                row["provider_display_name"] = json!(default.display_name);
            }
            row["fetched_at"] = json!(fetched_at);
            if !row["error"].is_null() {
                row["error"] = if row["error"] == "quota endpoint is not configured" {
                    json!("quota endpoint is not configured")
                } else {
                    json!("quota unavailable on remote Mixin")
                };
            }
        }
        Ok(rows)
    })
}

/// UTC midnight on the first day of the next month.
fn next_month_reset() -> Option<String> {
    use chrono::Datelike as _;
    let now = chrono::Utc::now().date_naive();
    let next = now
        .with_day(1)?
        .checked_add_months(chrono::Months::new(1))?
        .and_hms_opt(0, 0, 0)?;
    Some(
        chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(next, chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}

async fn remote_rows(provider: &crate::provider::ProviderRuntime) -> Vec<Value> {
    let id = provider.id();
    let name = provider.display_name();
    let result = crate::provider::remote::get::<Vec<Value>>(provider.definition(), "quotas").await;
    let mut rows = match result {
        Ok(rows) => rows,
        Err(error) => {
            return vec![json!({
                "provider_id": id, "provider_display_name": name, "display_name": name,
                "quota_id": "quota", "label": "Quota", "error": error.to_string(),
            })];
        }
    };
    for row in &mut rows {
        let Some(child) = row["provider_id"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.contains('/'))
        else {
            return vec![
                json!({"provider_id": id, "provider_display_name": name, "display_name": name,
                "quota_id": "quota", "label": "Quota", "error": "invalid remote Mixin quota"}),
            ];
        };
        let child = child.to_owned();
        let display = row["provider_display_name"].as_str().unwrap_or(&child);
        let label = row["label"].as_str().unwrap_or("Quota");
        let window = row["quota_id"].as_str().unwrap_or("quota");
        let title = format!("{display} \u{b7} {name}");
        let local_label = format!("{display} \u{b7} {label}");
        let remote_label = label.to_owned();
        let full_label = format!("{title} \u{b7} {label}");
        row["quota_id"] = json!(format!("{child}/{window}"));
        row["provider_id"] = json!(format!("{id}/{child}"));
        row["remote_provider_id"] = json!(child);
        row["remote_gateway_id"] = json!(id);
        row["remote_window_label"] = json!(remote_label);
        row["provider_display_name"] = json!(title);
        row["display_name"] = json!(full_label);
        row["label"] = json!(local_label);
    }
    rows
}

pub async fn rows(provider_filter: Option<&str>) -> anyhow::Result<Vec<serde_json::Value>> {
    let stored = load_stored_config()?.unwrap_or_default();
    let config = crate::config::GatewayConfig::from_stored_config().ok();
    let providers = crate::application::provider::runtime_providers(stored.providers)?;
    let (filter, child) = match provider_filter.and_then(|id| id.split_once('/')) {
        Some((id, child)) if providers.iter().any(|p| p.id == id && p.is_remote_mixin()) => {
            (Some(id), Some(child))
        }
        _ => (provider_filter, None),
    };
    let mut results = collect(providers, config.as_ref(), filter).await?;
    if let Some(child) = child {
        if let Some(error) = results
            .iter()
            .find(|row| row["provider_id"].as_str() == filter)
            .and_then(|row| row["error"].as_str())
        {
            anyhow::bail!("{error}");
        }
        results.retain(|row| row["remote_provider_id"].as_str() == Some(child));
        anyhow::ensure!(
            !results.is_empty(),
            "remote provider is unavailable: {child}"
        );
    }
    Ok(results)
}

async fn collect(
    providers: Vec<crate::provider::ProviderDefinition>,
    config: Option<&crate::config::GatewayConfig>,
    provider_filter: Option<&str>,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let default_official = config.and_then(|config| {
        crate::catalog::official_models::default_account_ready(config)
            .then(|| config.default_openai_provider().cloned())
            .flatten()
    });
    let default_id = default_official
        .as_ref()
        .map(|provider| provider.id.as_str());
    let registry = ProviderRegistry::new(providers)?;
    if registry.providers().is_empty() && default_id.is_none() {
        anyhow::bail!(ErrorReason::SetupRequired.error("provider configuration is missing"));
    }
    validate_quota_filter(&registry, default_id, provider_filter)?;
    let client = crate::platform::proxy::auto_proxy(reqwest::Client::builder())
        .timeout(Duration::from_secs(10))
        .build()?;
    let provider_jobs = registry
        .providers()
        .iter()
        .enumerate()
        .filter(|(_, provider)| {
            default_id != Some(provider.id())
                && provider.definition().enabled
                && provider_filter.is_none_or(|filter| filter == provider.id())
        })
        .map(|(index, provider)| {
            let client = client.clone();
            async move {
                if provider.definition().is_remote_mixin() {
                    return (index, remote_rows(provider).await);
                }
                let mut provider_results = Vec::new();
                if let Some(plugin_id) = provider.definition().native_plugin_id.as_deref() {
                    match crate::application::native_plugins::fetch_provider_quota_rows(
                        plugin_id,
                        provider.definition(),
                    )
                    .await
                    {
                        Ok(rows) => provider_results.extend(rows),
                        Err(error) => provider_results.push(serde_json::json!({
                            "provider_id": provider.id(),
                            "provider_display_name": provider.display_name(),
                            "display_name": provider.display_name(),
                            "quota_id": "quota",
                            "label": "Quota",
                            "currency": null,
                            "value": null,
                            "error": format!("{error:#}"),
                            "stale_at": null,
                        })),
                    }
                    return (index, provider_results);
                }
                if provider.definition().preset_id.as_deref() == Some("openai") {
                    let result = async {
                        let value = crate::application::ech::fetch_openai_account_resource(
                            provider.definition(),
                            false,
                        )
                        .await?;
                        official_quota_rows(&value)
                    }.await;
                    match result {
                        Ok(rows) => for mut row in rows {
                            row["provider_id"] = serde_json::json!(provider.id());
                            row["provider_display_name"] = serde_json::json!(provider.display_name());
                            let label = row["display_name"].as_str().unwrap_or("Quota");
                            row["display_name"] = serde_json::json!(format!("{} {}", provider.display_name(), label.strip_prefix("OpenAI ").unwrap_or(label)));
                            provider_results.push(row);
                        },
                        Err(error) => provider_results.push(serde_json::json!({
                            "provider_id": provider.id(), "provider_display_name": provider.display_name(),
                            "display_name": provider.display_name(), "quota_id": "quota", "label": "Quota",
                            "value": null, "error": error.to_string(), "stale_at": null,
                        })),
                    }
                    return (index, provider_results);
                }
                if provider.definition().preset_id.as_deref() == Some("kiro") && provider.quota_url().is_none() {
                    match crate::provider::fetch_kiro_quota(provider).await {
                        Ok(rows) => for mut row in rows {
                            row["provider_id"] = serde_json::json!(provider.id());
                            row["provider_display_name"] = serde_json::json!(provider.display_name());
                            row["display_name"] = serde_json::json!(format!("{} {}", provider.display_name(), row["label"].as_str().unwrap_or("Credits")));
                            row["value"] = row["used"].clone();
                            row["stale_at"] = serde_json::Value::Null;
                            provider_results.push(row);
                        },
                        Err(error) => provider_results.push(serde_json::json!({
                            "provider_id": provider.id(), "provider_display_name": provider.display_name(),
                            "display_name": provider.display_name(), "quota_id": "quota", "label": "Quota",
                            "value": null, "error": format!("{error:#}"), "stale_at": null,
                        })),
                    }
                    return (index, provider_results);
                }
                if provider.definition().preset_id.as_deref() == Some("claude-code") {
                    match crate::provider::fetch_claude_code_quota(provider) {
                        Ok(rows) => for mut row in rows {
                            row["provider_id"] = serde_json::json!(provider.id());
                            row["provider_display_name"] = serde_json::json!(provider.display_name());
                            row["display_name"] = serde_json::json!(format!("{} {}", provider.display_name(), row["label"].as_str().unwrap_or("")));
                            provider_results.push(row);
                        },
                        Err(error) => provider_results.push(serde_json::json!({
                            "provider_id": provider.id(), "provider_display_name": provider.display_name(),
                            "display_name": provider.display_name(), "quota_id": "quota", "label": "Quota",
                            "currency": null, "value": null, "error": format!("{error:#}"), "stale_at": null,
                        })),
                    }
                    return (index, provider_results);
                }
                if provider.definition().preset_id.as_deref() == Some("agy")
                    && provider.quota_url().is_none() {
                    match crate::provider::fetch_agy_quota(provider.definition()).await {
                        Ok(windows) => for window in windows {
                            provider_results.push(serde_json::json!({
                                "provider_id": provider.id(),
                                "provider_display_name": provider.display_name(),
                                "display_name": format!("{} {}", provider.display_name(), window.label),
                                "quota_id": window.id, "label": window.label,
                                "model_prefixes":crate::provider::agy::quota_prefixes(&window.id),
                                "currency": null, "unit": "percent", "source": "agy_oauth",
                                "value": 100.0 - window.remaining_percent,
                                "used": 100.0 - window.remaining_percent, "limit": 100.0,
                                "remaining": window.remaining_percent, "reset_at": window.reset_at,
                                "window_seconds": window.window_seconds,
                                "error": null, "stale_at": null,
                            }));
                        },
                        Err(error) => provider_results.push(serde_json::json!({
                            "provider_id": provider.id(), "provider_display_name": provider.display_name(),
                            "display_name": provider.display_name(), "quota_id": "quota", "label": "Quota",
                            "currency": null, "value": null, "error": format!("{error:#}"), "stale_at": null,
                        })),
                    }
                    return (index, provider_results);
                }
                if provider.quota_parser() == ProviderQuotaParser::OpenCodeGo && provider.quota_url().is_none() {
                    provider_results.extend(
                        fetch_opencode_go_quota_results(
                            &client,
                            provider.definition(),
                            OPENCODE_GO_DASHBOARD_BASE,
                        )
                        .await,
                    );
                    return (index, provider_results);
                }
                let Some(url) = provider.quota_url() else {
                    provider_results.push(serde_json::json!({
                        "provider_id": provider.id(),
                        "provider_display_name": provider.display_name(),
                        "display_name": provider.display_name(),
                        "quota_id": "quota",
                        "label": "Quota",
                        "currency": provider.quota_currency(),
                        "value": null,
                        "error": "quota endpoint is not configured",
                        "stale_at": null,
                    }));
                    return (index, provider_results);
                };
                let result = fetch_provider_quota_usage(provider, &url, None).await;
                match result {
                    Ok((_, Value::Array(rows))) if provider.quota_parser() == ProviderQuotaParser::OpenCodeGo => {
                        provider_results.extend(rows);
                    }
                    Ok((usage, raw)) => {
                        let currency = if usage.raw_unit {
                            None
                        } else {
                            usage.currency.as_deref().or(provider.quota_currency())
                        };
                        let mut row = serde_json::json!({
                            "provider_id": provider.id(),
                            "provider_display_name": provider.display_name(),
                            "display_name": provider.display_name(),
                            "quota_id": "quota",
                            "label": "Quota",
                            "currency": currency,
                            "value": usage.used,
                            "used": usage.used,
                            "limit": usage.limit,
                            "remaining": usage.remaining,
                            "error": null,
                            "stale_at": null,
                        });
                        // Only explicitly metered, renewing windows qualify.
                        // A percent gauge needs opt-in sampling, never token inference.
                        let window = if raw["data"].is_object() { &raw["data"] } else { &raw };
                        if provider.quota_parser() == ProviderQuotaParser::BaiduOneApi
                            && row["reset_at"].is_null()
                            && window["data"]["month_quota_limit"].as_f64().is_some()
                            && let Some(reset) = next_month_reset()
                        {
                            // OneAPI's month_quota_limit renews at the start of
                            // the next UTC month even when the vendor omits it.
                            row["reset_at"] = json!(reset);
                        }
                        if provider.quota_parser() == ProviderQuotaParser::Generic
                            && matches!(window["unit"].as_str(), Some("requests" | "tokens" | "percent"))
                            && let Some(total) = window["limit"].as_u64()
                            && usage.limit == Some(total as f64)
                            && let Some(reset) = window["reset_at"].as_str()
                            && chrono::DateTime::parse_from_rfc3339(reset).is_ok()
                        {
                            row["limit"] = json!(total);
                            row["unit"] = window["unit"].clone();
                            row["currency"] = Value::Null;
                            row["reset_at"] = json!(reset);
                            if let Some(span)=window["window_seconds"].as_u64().filter(|n|*n>0){
                                row["window_seconds"]=json!(span);
                            }
                        }
                        row["raw"] = raw;
                        provider_results.push(row);
                    }
                    Err(error) => provider_results.push(serde_json::json!({
                        "provider_id": provider.id(),
                        "provider_display_name": provider.display_name(),
                        "display_name": provider.display_name(),
                        "quota_id": "quota",
                        "label": "Quota",
                        "currency": provider.quota_currency(),
                        "value": null,
                        "error": error.to_string(),
                        "stale_at": null,
                    })),
                }
                (index, provider_results)
            }
        }).collect::<Vec<_>>();
    let mut completed_jobs = stream::iter(provider_jobs)
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
    completed_jobs.sort_by_key(|(index, _)| *index);
    let results = completed_jobs
        .into_iter()
        .flat_map(|(_, provider_results)| provider_results)
        .collect::<Vec<_>>();
    let mut results = results;
    if let Some(provider) = default_official.as_ref()
        && provider_filter.is_none_or(|filter| filter == "official" || filter == provider.id)
    {
        let mut rows = fetch_official_quota_results(provider).await;
        if provider_filter == default_id {
            for row in &mut rows {
                row["provider_id"] = serde_json::json!(provider.id);
                row["provider_display_name"] = serde_json::json!(provider.display_name);
            }
        }
        results.extend(rows);
    }
    Ok(results)
}

fn validate_quota_filter(
    registry: &ProviderRegistry,
    default_id: Option<&str>,
    provider_filter: Option<&str>,
) -> anyhow::Result<()> {
    let Some(provider_id) = provider_filter else {
        return Ok(());
    };
    if provider_id == "official" || Some(provider_id) == default_id {
        if default_id.is_some() {
            return Ok(());
        }
        anyhow::bail!("official provider is unavailable outside Codex OAuth proxy mode");
    }
    let provider = registry.provider(provider_id).ok_or_else(|| {
        ErrorReason::ProviderNotFound.error(format!("unknown provider: {provider_id}"))
    })?;
    if !provider.definition().enabled {
        anyhow::bail!("provider is disabled: {provider_id}");
    }
    Ok(())
}

async fn fetch_official_quota_results(
    provider: &crate::provider::ProviderDefinition,
) -> Vec<serde_json::Value> {
    let result = async {
        let value = crate::application::ech::fetch_openai_account_resource(provider, false).await?;
        official_quota_rows(&value)
    }
    .await;
    match result {
        Ok(rows) => rows,
        Err(error) => vec![serde_json::json!({
            "provider_id": "official",
            "provider_display_name": "OpenAI",
            "display_name": "OpenAI",
            "quota_id": "quota",
            "label": "Quota",
            "value": null,
            "error": error.to_string(),
            "stale_at": null,
        })],
    }
}
