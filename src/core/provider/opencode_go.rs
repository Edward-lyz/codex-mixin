//! Subscription windows for the key used by OpenCode Go inference.

use std::time::Duration;

use crate::error::ErrorReason;
use anyhow::{bail, ensure};
use reqwest::{StatusCode, Url, header::ACCEPT};
use serde_json::{Value, json};

use super::quota::{read_quota_response, same_origin_quota_client};
use super::{ProviderDefinition, ProviderRuntime, registry::endpoint_url};

pub(super) fn usage_url(
    provider: &ProviderDefinition,
    configured: Option<Url>,
) -> anyhow::Result<Option<Url>> {
    // A saved workspace and cookie select the separate dashboard billing
    // flow. Never combine a workspace balance with another key's windows.
    if provider
        .quota_workspace_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty())
    {
        return Ok(None);
    }
    match configured {
        Some(url) => Ok(Some(url)),
        None => endpoint_url(&provider.base_url, "/v1/usage").map(Some),
    }
}

/// Read the independent plan windows for the CLI quota command. This endpoint
/// reports percentages, with no wallet balance or dollar usage.
pub(super) async fn fetch_windows(
    provider: &ProviderRuntime,
    url: &Url,
    timeout: Option<Duration>,
) -> anyhow::Result<Vec<Value>> {
    ensure!(
        url.origin() == provider.api_url().origin()
            && url.username().is_empty()
            && url.password().is_none(),
        "OpenCode Go usage must be on the same origin as the configured API"
    );
    let client = same_origin_quota_client()?;
    let mut request =
        provider.apply_auth(client.get(url.clone()).header(ACCEPT, "application/json"));
    if let Some(timeout) = timeout {
        request = request.timeout(timeout);
    }
    let response = provider
        .apply_session_affinity(request, None)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    match response.status() {
        StatusCode::UNAUTHORIZED => {
            bail!(ErrorReason::CredentialsRejected.error(
                "OpenCode Go rejected the API key (401). Check the configured key.",
            ))
        }
        StatusCode::FORBIDDEN => bail!(ErrorReason::AccessDenied.error(
            "OpenCode Go denied access (403). Check that this key belongs to a workspace and member covered by the subscription.",
        )),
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
