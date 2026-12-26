//! Subscription windows for the key used by OpenCode Go inference.

use anyhow::{bail, ensure};
use reqwest::{StatusCode, header::ACCEPT};
use serde_json::{Value, json};

use super::quota::{read_quota_response, same_origin_quota_client};
use super::{ProviderQuotaParser, ProviderRuntime, registry::endpoint_url};

/// Read the independent plan windows for the CLI quota command. This endpoint
/// reports percentages, with no wallet balance or dollar usage.
pub async fn fetch_opencode_go_quota(provider: &ProviderRuntime) -> anyhow::Result<Vec<Value>> {
    ensure!(
        provider.quota_parser() == ProviderQuotaParser::OpenCodeGo,
        "OpenCode Go quota requires the OpenCode Go parser"
    );
    let url = match provider.quota_url() {
        Some(url) => url,
        None => endpoint_url(&provider.definition().base_url, "/v1/usage")?,
    };
    ensure!(
        url.origin() == provider.api_url().origin()
            && url.username().is_empty()
            && url.password().is_none(),
        "OpenCode Go usage must be on the same origin as the configured API"
    );
    let client = same_origin_quota_client()?;
    let request = provider.apply_auth(client.get(url).header(ACCEPT, "application/json"));
    let response = provider
        .apply_session_affinity(request, None)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    match response.status() {
        StatusCode::UNAUTHORIZED => {
            bail!("OpenCode Go rejected the API key (401). Check the configured key.")
        }
        StatusCode::FORBIDDEN => bail!(
            "OpenCode Go denied access (403). Check that this key belongs to a workspace and member covered by the subscription."
        ),
        _ => {}
    }
    let value = read_quota_response(response).await?;
    ensure!(
        value["error"].is_null() && value["type"] != "error",
        "OpenCode Go declined the usage request"
    );
    let mut rows = Vec::new();
    for (field, id, label, seconds) in [
        ("rolling", "five_hour", "5h", Some(5 * 3_600)),
        ("weekly", "weekly", "Weekly", Some(7 * 86_400)),
        // Billing months have different lengths. Use the reported reset.
        ("monthly", "monthly", "Monthly", None),
    ] {
        let meter = &value["usage"][field];
        let Some(used) = meter["percent"]
            .as_f64()
            .filter(|p| (0.0..=100.0).contains(p))
        else {
            continue;
        };
        match meter["status"].as_str() {
            Some("ok") => {}
            Some("rate-limited") if used == 100.0 => {}
            _ => continue,
        }
        // Only an idle rolling window returns a placeholder (now + 5h).
        // A week and a billing month already have a reset at zero usage.
        let reset_at = meter["resetsAt"]
            .as_str()
            .filter(|_| field != "rolling" || used > 0.0)
            .filter(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).is_ok());
        rows.push(json!({
            "provider_id": provider.id(), "provider_display_name": provider.display_name(),
            "display_name": format!("{} {label}", provider.display_name()),
            "quota_id": id, "label": label, "currency": null, "unit": "percent",
            "value": used, "used": used, "limit": 100.0, "remaining": 100.0 - used,
            "reset_at": reset_at, "window_seconds": seconds, "error": null, "stale_at": null,
        }));
    }
    ensure!(
        !rows.is_empty(),
        "OpenCode Go returned no valid plan usage windows"
    );
    Ok(rows)
}
