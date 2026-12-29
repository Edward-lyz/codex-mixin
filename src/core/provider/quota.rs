//! Parsing provider quota/balance responses.
//!
//! Each preset declares a ProviderQuotaParser; this module turns the raw
//! JSON that a quota endpoint returned into a uniform usage summary.

use std::sync::OnceLock;
use std::time::Duration;

use super::{ProviderAuthHeader, ProviderQuotaParser, ProviderRuntime};

const AUX_QUOTA_METADATA_TIMEOUT: Duration = Duration::from_millis(2500);
const MAX_QUOTA_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_QUOTA_REDIRECTS: usize = 3;
const GO_WINDOWS_ONLY: &str = "Use the quota command to read the separate OpenCode Go plan windows";

// Keep the last percentage point for in-flight turns. This is an admission
// threshold, never a correction to measured usage or shared-device accounting.
pub(crate) const SUBSCRIPTION_RESERVE_PERCENT: f64 = 1.0;

pub(crate) struct SubscriptionWindow {
    pub remaining_percent: f64,
    pub reset_at: Option<i64>,
    pub model_prefixes: Option<&'static [&'static str]>,
}

// Only the main Codex allowance applies across the account. Additional
// feature-specific limits must not disable unrelated requests.
pub(crate) async fn codex_subscription_windows(
    response: reqwest::Response,
) -> anyhow::Result<Vec<SubscriptionWindow>> {
    let usage = read_quota_response(response).await?;
    let limits = &usage["rate_limit"];
    Ok(["primary_window", "secondary_window"]
        .into_iter()
        .filter_map(|name| {
            let window = &limits[name];
            let used = &window["used_percent"];
            let used = used.as_f64().or_else(|| used.as_str()?.parse().ok())?;
            let reset_at = match &window["reset_at"] {
                serde_json::Value::Null => None,
                value => Some(value.as_i64()?),
            };
            used.is_finite().then_some(SubscriptionWindow {
                remaining_percent: 100.0 - used,
                reset_at,
                model_prefixes: None,
            })
        })
        .collect())
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuotaUsageSummary {
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub remaining: Option<f64>,
    pub currency: Option<String>,
    /// True when amounts are unconverted server quota/token units and must NOT
    /// be labeled with a stored currency code (e.g. when `/api/status` is absent
    /// or reports `TOKENS`).
    pub raw_unit: bool,
    /// Conversion divisor applied to raw server counters (e.g. `quota_per_unit`
    /// or `100.0` for cents), so benchmark delta checks reject samples if the
    /// server changed conversion scale mid-run.
    pub(crate) scale: Option<f64>,
}

enum StatusProbeOutcome {
    Found(NewApiStatusMetadata),
    /// Server responded normally but is not a New-API `/api/status` JSON endpoint
    /// (e.g. 404 or HTML), so standard OpenAI billing semantics apply.
    NotNewApi,
    /// Network/timeout error: cannot confirm whether the server uses TOKENS display.
    Unavailable,
}

/// Server-reported display metadata from a New-API / One-API `/api/status`
/// endpoint, including the optional USD-to-CNY exchange rate.
#[derive(Clone, Debug, Default, PartialEq)]
struct NewApiStatusMetadata {
    quota_per_unit: Option<f64>,
    usd_exchange_rate: Option<f64>,
    display_in_currency: bool,
    display_type: Option<String>,
}

impl NewApiStatusMetadata {
    fn currency(&self) -> Option<String> {
        if !self.display_in_currency {
            return None;
        }
        match self.display_type.as_deref() {
            Some("USD") => Some("USD".to_owned()),
            Some("CNY") => Some("CNY".to_owned()),
            Some("TOKENS") => None,
            // Older One-API/New-API builds set `display_in_currency: true`
            // without `quota_display_type`, which defaults to USD.
            None => Some("USD".to_owned()),
            _ => None,
        }
    }

    fn is_tokens_display(&self) -> bool {
        self.display_type.as_deref() == Some("TOKENS") || !self.display_in_currency
    }

    // Token counters are raw units per USD. The billing endpoints already
    // apply the site's exchange rate and must not use this conversion.
    fn token_conversion(&self) -> Option<(f64, String)> {
        let currency = self.currency()?;
        let mut scale = self.quota_per_unit?;
        if currency == "CNY" {
            scale /= self.usd_exchange_rate?;
        }
        (scale.is_finite() && scale > 0.0).then_some((scale, currency))
    }
}

fn parse_new_api_status(value: &serde_json::Value) -> Option<NewApiStatusMetadata> {
    let data = value.get("data").filter(|data| data.is_object())?;
    let positive_rate = |field: &str| {
        data.get(field)
            .and_then(json_f64)
            .filter(|rate| rate.is_finite() && *rate > 0.0)
    };
    let quota_per_unit = positive_rate("quota_per_unit");
    let display_in_currency = data
        .get("display_in_currency")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let display_type = data
        .get("quota_display_type")
        .and_then(serde_json::Value::as_str)
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty());
    if quota_per_unit.is_none() && display_type.is_none() && !display_in_currency {
        return None;
    }
    Some(NewApiStatusMetadata {
        quota_per_unit,
        usd_exchange_rate: positive_rate("usd_exchange_rate"),
        display_in_currency,
        display_type,
    })
}

/// Derives the `/api/status` URL for New-API / One-API style endpoints while
/// preserving any mount path prefix (e.g. `/tenant/api/usage/token/` -> `/tenant/api/status`).
fn new_api_status_url(quota_url: &reqwest::Url) -> Option<reqwest::Url> {
    let path = quota_url.path().trim_end_matches('/');
    let prefix = path
        .strip_suffix("/api/usage/token")
        .or_else(|| path.strip_suffix("/v1/dashboard/billing/usage"))
        .or_else(|| path.strip_suffix("/dashboard/billing/usage"))?;
    let mut status = quota_url.clone();
    status.set_path(&format!("{prefix}/api/status"));
    status.set_query(None);
    status.set_fragment(None);
    Some(status)
}

/// Returns the paired OpenAI-compatible subscription endpoint when `usage_url`
/// points to a `.../dashboard/billing/usage` resource.
fn quota_subscription_url(usage_url: &reqwest::Url) -> Option<reqwest::Url> {
    let trimmed = usage_url.path().trim_end_matches('/');
    let prefix = trimmed.strip_suffix("/dashboard/billing/usage")?;
    let mut sub = usage_url.clone();
    sub.set_path(&format!("{prefix}/dashboard/billing/subscription"));
    sub.set_query(None);
    sub.set_fragment(None);
    Some(sub)
}

/// Builds a shared HTTP client that restricts redirects to the initial
/// `(scheme, host, port)` so provider secret headers (`x-api-key`,
/// `x-goog-api-key`, custom headers) cannot leak across origins and
/// unauthenticated status probes cannot be redirected to local hosts.
pub(super) fn same_origin_quota_client() -> anyhow::Result<reqwest::Client> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let built = crate::platform::proxy::auto_proxy(reqwest::Client::builder())
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            // `previous()` includes the initial URL, so `> MAX_QUOTA_REDIRECTS`
            // permits up to `MAX_QUOTA_REDIRECTS` hops.
            if attempt.previous().len() > MAX_QUOTA_REDIRECTS {
                return attempt.stop();
            }
            let same_origin = attempt.previous().first().is_some_and(|origin| {
                let next = attempt.url();
                origin.scheme() == next.scheme()
                    && origin.host_str() == next.host_str()
                    && origin.port_or_known_default() == next.port_or_known_default()
            });
            if same_origin {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()?;
    let _ = CLIENT.set(built.clone());
    Ok(built)
}

/// Sends an authenticated GET request to a provider quota endpoint. When a
/// provider uses `x-api-key` for inference (e.g. Anthropic Messages) but its
/// billing/quota route expects `Authorization: Bearer`, retries once with
/// Bearer auth on 401/403.
async fn send_quota_get(
    client: &reqwest::Client,
    provider: &ProviderRuntime,
    url: &reqwest::Url,
    timeout: Option<Duration>,
) -> anyhow::Result<reqwest::Response> {
    let mut req = provider.apply_auth(
        client
            .get(url.clone())
            .header(reqwest::header::ACCEPT, "application/json"),
    );
    if let Some(timeout) = timeout {
        req = req.timeout(timeout);
    }
    let response = req.send().await.map_err(reqwest::Error::without_url)?;
    if matches!(
        response.status(),
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) && provider.definition().auth.header == ProviderAuthHeader::XApiKey
        && !provider.definition().auth.api_key.is_empty()
    {
        let mut retry = provider.apply_protocol_headers(
            client
                .get(url.clone())
                .bearer_auth(&provider.definition().auth.api_key)
                .header(reqwest::header::ACCEPT, "application/json"),
            provider.protocol(),
        );
        if let Some(timeout) = timeout {
            retry = retry.timeout(timeout);
        }
        return Ok(retry.send().await.map_err(reqwest::Error::without_url)?);
    }
    Ok(response)
}

enum BoundedRead {
    Ok(Vec<u8>),
    TooLarge,
    IoError(reqwest::Error),
}

async fn read_bounded_bytes(mut response: reqwest::Response, limit: usize) -> BoundedRead {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return BoundedRead::TooLarge;
    }
    let mut buf = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > limit {
                    return BoundedRead::TooLarge;
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => return BoundedRead::Ok(buf),
            Err(error) => return BoundedRead::IoError(error),
        }
    }
}

// Some relays reject a balance query in a successful HTTP envelope. They
// may echo headers or other request details. Return only fixed guidance.
fn quota_refused(value: &serde_json::Value) -> bool {
    value.get("success").and_then(serde_json::Value::as_bool) == Some(false)
}

fn quota_failure(
    status: Option<reqwest::StatusCode>,
    value: Option<&serde_json::Value>,
) -> anyhow::Error {
    let reason = status.map_or_else(
        || "quota endpoint reported failure".to_owned(),
        |status| format!("quota endpoint returned {status}"),
    );
    if value
        .and_then(|value| value.get("message"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|message| message.to_ascii_lowercase().contains("new-api-user"))
    {
        return anyhow::anyhow!(
            "{reason}. Check the account's New-Api-User header or use /api/usage/token/ for an API key"
        );
    }
    anyhow::anyhow!(reason)
}

async fn fetch_optional_json(
    client: &reqwest::Client,
    provider: Option<&ProviderRuntime>,
    url: &reqwest::Url,
    timeout: Duration,
) -> Option<serde_json::Value> {
    let resp = match provider {
        Some(provider) => send_quota_get(client, provider, url, Some(timeout))
            .await
            .ok()?,
        None => client
            .get(url.clone())
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(timeout)
            .send()
            .await
            .ok()?,
    };
    if !resp.status().is_success() {
        return None;
    }
    let BoundedRead::Ok(bytes) =
        tokio::time::timeout(timeout, read_bounded_bytes(resp, MAX_QUOTA_RESPONSE_BYTES))
            .await
            .ok()?
    else {
        return None;
    };
    serde_json::from_slice(&bytes)
        .ok()
        .filter(|value| !quota_refused(value))
}

async fn fetch_new_api_status_outcome(
    client: &reqwest::Client,
    url: &reqwest::Url,
    timeout: Duration,
) -> StatusProbeOutcome {
    let Ok(resp) = client
        .get(url.clone())
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(timeout)
        .send()
        .await
    else {
        return StatusProbeOutcome::Unavailable;
    };
    let status = resp.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return StatusProbeOutcome::Unavailable;
    }
    if !status.is_success() {
        return StatusProbeOutcome::NotNewApi;
    }
    let Ok(read_result) =
        tokio::time::timeout(timeout, read_bounded_bytes(resp, MAX_QUOTA_RESPONSE_BYTES)).await
    else {
        return StatusProbeOutcome::Unavailable;
    };
    let bytes = match read_result {
        BoundedRead::Ok(bytes) => bytes,
        BoundedRead::TooLarge => return StatusProbeOutcome::NotNewApi,
        BoundedRead::IoError(_) => return StatusProbeOutcome::Unavailable,
    };
    let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return StatusProbeOutcome::NotNewApi;
    };
    if quota_refused(&raw) {
        return StatusProbeOutcome::Unavailable;
    }
    match parse_new_api_status(&raw) {
        Some(meta) => StatusProbeOutcome::Found(meta),
        None => StatusProbeOutcome::NotNewApi,
    }
}

pub(super) async fn read_quota_response(
    response: reqwest::Response,
) -> anyhow::Result<serde_json::Value> {
    let status = response.status();
    let bytes = match read_bounded_bytes(response, MAX_QUOTA_RESPONSE_BYTES).await {
        BoundedRead::Ok(bytes) => bytes,
        BoundedRead::TooLarge => {
            anyhow::bail!("quota endpoint response exceeded size limit")
        }
        BoundedRead::IoError(error) => return Err(error.without_url().into()),
    };
    let parsed = serde_json::from_slice(&bytes);
    if !status.is_success() {
        return Err(quota_failure(Some(status), parsed.as_ref().ok()));
    }
    let value = parsed?;
    if quota_refused(&value) {
        return Err(quota_failure(None, Some(&value)));
    }
    Ok(value)
}

/// Fetches and parses a provider's quota endpoint together with any paired
/// `/dashboard/billing/subscription` and `/api/status` metadata.
/// The main usage response body is read inside its own future so slow optional
/// metadata calls never expire or stall the primary response.
///
/// Scalar endpoints return their summary and original JSON. OpenCode Go has
/// independent plan windows and no single amount. Its amounts stay unknown
/// and the payload is the array of normalized quota rows for the CLI.
pub async fn fetch_provider_quota_usage(
    provider: &ProviderRuntime,
    url: &reqwest::Url,
    timeout: Option<Duration>,
) -> anyhow::Result<(QuotaUsageSummary, serde_json::Value)> {
    if provider.quota_parser() == ProviderQuotaParser::OpenCodeGo {
        let rows = super::opencode_go::fetch_windows(provider, url, timeout).await?;
        let summary = QuotaUsageSummary {
            used: None,
            limit: None,
            remaining: None,
            currency: None,
            raw_unit: true,
            scale: None,
        };
        return Ok((summary, serde_json::Value::Array(rows)));
    }
    fetch_provider_quota_usage_with_parser(provider, url, provider.quota_parser(), timeout).await
}

pub(crate) async fn fetch_provider_quota_usage_with_parser(
    provider: &ProviderRuntime,
    url: &reqwest::Url,
    parser: ProviderQuotaParser,
    timeout: Option<Duration>,
) -> anyhow::Result<(QuotaUsageSummary, serde_json::Value)> {
    if parser == ProviderQuotaParser::OpenCodeGo {
        anyhow::bail!(GO_WINDOWS_ONLY);
    }
    let client = same_origin_quota_client()?;
    let sub_url = (parser == ProviderQuotaParser::Generic)
        .then(|| quota_subscription_url(url))
        .flatten();
    let status_url = (parser == ProviderQuotaParser::Generic)
        .then(|| new_api_status_url(url))
        .flatten();

    let usage_fut = async {
        let response = send_quota_get(&client, provider, url, timeout).await?;
        read_quota_response(response).await
    };
    let sub_fut = async {
        let sub_url = sub_url?;
        fetch_optional_json(
            &client,
            Some(provider),
            &sub_url,
            AUX_QUOTA_METADATA_TIMEOUT,
        )
        .await
    };
    let status_fut = async {
        match status_url {
            Some(status_url) => {
                fetch_new_api_status_outcome(&client, &status_url, AUX_QUOTA_METADATA_TIMEOUT).await
            }
            None => StatusProbeOutcome::NotNewApi,
        }
    };

    let (usage_res, sub_value, status_outcome) = tokio::join!(usage_fut, sub_fut, status_fut);
    let value = usage_res?;
    let status_meta = match &status_outcome {
        StatusProbeOutcome::Found(meta) => Some(meta),
        StatusProbeOutcome::NotNewApi | StatusProbeOutcome::Unavailable => None,
    };
    let summary = if parser == ProviderQuotaParser::Generic && quota_subscription_url(url).is_some()
    {
        openai_billing_quota_usage(&value, sub_value.as_ref(), &status_outcome)
            .or_else(|_| quota_usage_with_status(parser, &value, status_meta))?
    } else {
        quota_usage_with_status(parser, &value, status_meta)?
    };
    Ok((summary, value))
}

/// Parses an OpenAI-compatible `/dashboard/billing/usage` response combined
/// with an optional paired `/dashboard/billing/subscription` response and
/// `/api/status` probe outcome.
fn openai_billing_quota_usage(
    usage_value: &serde_json::Value,
    subscription_value: Option<&serde_json::Value>,
    status_outcome: &StatusProbeOutcome,
) -> anyhow::Result<QuotaUsageSummary> {
    let raw_used = first_quota_value(usage_value, &["total_usage"])
        .ok_or_else(|| anyhow::anyhow!("billing usage response does not contain total_usage"))?;
    let has_usd_limit = subscription_value.is_some_and(|sub| {
        first_quota_value(
            sub,
            &["hard_limit_usd", "system_hard_limit_usd", "soft_limit_usd"],
        )
        .is_some()
    });
    // If `/api/status` timed out, we cannot confirm whether this backend uses
    // `TOKENS` display mode, so `total_usage` stays unlabeled; the `/100`
    // divisor below still applies because every backend reports it scaled.
    let (converted, currency, allow_usd_limit) = match status_outcome {
        StatusProbeOutcome::Found(meta) => {
            if meta.is_tokens_display() {
                (false, None, false)
            } else {
                let curr = meta.currency();
                let conv = curr.is_some();
                (conv, curr, conv)
            }
        }
        StatusProbeOutcome::NotNewApi => {
            if has_usd_limit {
                (true, Some("USD".to_owned()), true)
            } else {
                (false, None, false)
            }
        }
        StatusProbeOutcome::Unavailable => (false, None, false),
    };
    // OpenAI's billing API and the One-API/New-API reimplementations always
    // report `total_usage` as `amount * 100`, including when the amount is a
    // raw quota counter (`TOKENS` display mode). Only the currency label
    // depends on the display mode, so the divisor is unconditional.
    let scale = 100.0;
    let used = raw_used / scale;
    let limit = if allow_usd_limit {
        subscription_value.and_then(|sub| {
            first_quota_value(
                sub,
                &[
                    "hard_limit_usd",
                    "system_hard_limit_usd",
                    "soft_limit_usd",
                    "limit",
                ],
            )
        })
    } else {
        subscription_value.and_then(|sub| first_quota_value(sub, &["limit"]))
    };
    let remaining = limit.map(|limit| (limit - used).max(0.0));
    Ok(QuotaUsageSummary {
        used: Some(used),
        limit,
        remaining,
        currency,
        raw_unit: !converted,
        scale: Some(scale),
    })
}

/// JSON pointers, in priority order, that hold the used amount of a quota
/// response for the given parser.
pub fn quota_usage_pointers(parser: ProviderQuotaParser) -> &'static [&'static str] {
    match parser {
        ProviderQuotaParser::BaiduOneApi => super::baidu::quota::usage_pointers(),
        ProviderQuotaParser::OpenRouter => &["/data/total_usage"],
        ProviderQuotaParser::DeepSeek => &[],
        ProviderQuotaParser::OpenCodeGo => &[],
        ProviderQuotaParser::Generic => &[
            "/data/used_quota",
            "/data/total_usage",
            "/data/total_used",
            "/data/used",
            "/data/spent",
            "/data/cost",
            "/data/actual_cost",
            "/usage/total/actual_cost",
            "/data/usage/total/actual_cost",
            "/used_quota",
            "/total_usage",
            "/total_used",
            "/used",
            "/spent",
            "/cost",
            "/actual_cost",
        ],
    }
}

pub fn quota_usage(
    parser: ProviderQuotaParser,
    value: &serde_json::Value,
) -> anyhow::Result<QuotaUsageSummary> {
    if quota_refused(value) {
        return Err(quota_failure(None, Some(value)));
    }
    quota_usage_with_status(parser, value, None)
}

fn quota_usage_with_status(
    parser: ProviderQuotaParser,
    value: &serde_json::Value,
    status_meta: Option<&NewApiStatusMetadata>,
) -> anyhow::Result<QuotaUsageSummary> {
    if parser == ProviderQuotaParser::Generic
        && value["mode"] == "unrestricted"
        && value["unit"] == "USD"
        && value.get("balance").is_some()
        && value["subscription"].is_null()
    {
        return sub2api_wallet_usage(value);
    }
    if parser == ProviderQuotaParser::DeepSeek {
        return deepseek_quota_usage(value);
    }
    if parser == ProviderQuotaParser::OpenCodeGo {
        anyhow::bail!(GO_WINDOWS_ONLY);
    }
    if parser == ProviderQuotaParser::Generic
        && let Some(data) = value.get("data")
        && data.get("object").and_then(serde_json::Value::as_str) == Some("token_usage")
    {
        return new_api_token_usage(data, status_meta);
    }
    let (used_fields, limit_fields, remaining_fields): (&[&str], &[&str], &[&str]) = match parser {
        ProviderQuotaParser::BaiduOneApi => super::baidu::quota::quota_fields(),
        ProviderQuotaParser::OpenRouter => (
            &["total_usage", "used", "usage"],
            &["total_credits", "limit", "total", "budget"],
            &["remaining", "remaining_quota", "available"],
        ),
        ProviderQuotaParser::Generic => (
            &[
                "used",
                "used_quota",
                "usage",
                "total_usage",
                "total_used",
                "spent",
                "cost",
                "consumed",
                "actual_cost",
            ],
            &[
                "limit",
                "total",
                "total_credits",
                "total_granted",
                "quota",
                "quota_limit",
                "month_quota_limit",
                "budget",
            ],
            &[
                "remaining",
                "remaining_quota",
                "available",
                "total_available",
                "balance",
            ],
        ),
        ProviderQuotaParser::DeepSeek | ProviderQuotaParser::OpenCodeGo => {
            anyhow::bail!("unsupported quota parser for JSON response");
        }
    };
    let used = first_quota_value(value, used_fields)
        .ok_or_else(|| anyhow::anyhow!("quota response does not contain a valid used amount"))?;
    let reported_remaining = first_quota_value(value, remaining_fields);
    let limit = first_quota_value(value, limit_fields)
        .or_else(|| reported_remaining.map(|remaining| used + remaining));
    let remaining = reported_remaining.or_else(|| limit.map(|limit| (limit - used).max(0.0)));
    Ok(QuotaUsageSummary {
        used: Some(used),
        limit,
        remaining,
        currency: None,
        raw_unit: false,
        scale: None,
    })
}

fn new_api_token_usage(
    data: &serde_json::Value,
    status_meta: Option<&NewApiStatusMetadata>,
) -> anyhow::Result<QuotaUsageSummary> {
    let unlimited = data
        .get("unlimited_quota")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    // An unlimited key's own counter can run below zero. Only its account
    // reports spendable funds. A capped key keeps its own balance, even at zero.
    let quota = if unlimited {
        data.get("user_quota").filter(|value| value.is_object())
    } else {
        Some(data)
    };
    let amount = |value: &serde_json::Value, field: &str| {
        value
            .get(field)
            .and_then(json_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
    };
    let reported_used = quota.and_then(|q| amount(q, "total_used"));
    let reported_limit = quota.and_then(|q| amount(q, "total_granted"));
    let wallet = quota.and_then(|q| amount(q, "total_available"));
    let plan = quota
        .filter(|_| unlimited)
        .and_then(|q| amount(q, "subscription_available"));
    let raw_remaining = match (wallet, plan) {
        (Some(wallet), Some(plan)) => Some(wallet + plan),
        _ => wallet.or(plan),
    };
    // Some relays return an empty account object when only the key's own
    // spending is visible. Never pair that spending with account counters.
    let raw_used = match (reported_used, reported_limit, raw_remaining) {
        (None, None, None) if unlimited => amount(data, "total_used"),
        _ => reported_used,
    };
    anyhow::ensure!(
        raw_used.is_some() || raw_remaining.is_some(),
        "token usage response contains no valid usage or balance"
    );
    // A renewing plan and wallet combined do not define a spending limit.
    let raw_limit = reported_limit.or_else(|| {
        raw_used
            .zip(wallet)
            .filter(|_| plan.is_none())
            .map(|(used, balance)| used + balance)
    });

    // Keep the effective divisor so a change in either rate invalidates a
    // benchmark delta. Unknown conversion metadata leaves all counters raw.
    let (scale, currency) = status_meta
        .and_then(NewApiStatusMetadata::token_conversion)
        .map_or((1.0, None), |(scale, code)| (scale, Some(code)));

    let raw_unit = currency.is_none();
    let used = raw_used.map(|v| v / scale);
    let limit = raw_limit.map(|v| v / scale);
    let remaining = raw_remaining
        .map(|v| v / scale)
        .or_else(|| limit.zip(used).map(|(l, u)| (l - u).max(0.0)));
    anyhow::ensure!(
        [used, limit, remaining]
            .into_iter()
            .flatten()
            .all(f64::is_finite),
        "token usage amount exceeds the supported range"
    );
    Ok(QuotaUsageSummary {
        used,
        limit,
        remaining,
        currency,
        raw_unit,
        scale: Some(scale),
    })
}

fn deepseek_quota_usage(value: &serde_json::Value) -> anyhow::Result<QuotaUsageSummary> {
    let balances = value
        .get("balance_infos")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("DeepSeek quota response has no balance_infos array"))?;
    let parsed = balances
        .iter()
        .filter_map(|entry| {
            let amount = entry.get("total_balance").and_then(json_f64)?;
            (amount.is_finite() && amount >= 0.0).then(|| {
                let currency = entry
                    .get("currency")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|currency| {
                        currency.len() == 3
                            && currency.bytes().all(|byte| byte.is_ascii_alphabetic())
                    })
                    .map(str::to_ascii_uppercase);
                (amount, currency)
            })
        })
        .collect::<Vec<_>>();
    let balance = parsed
        .iter()
        .find(|(amount, _)| *amount > 0.0)
        .or_else(|| parsed.first())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("DeepSeek quota response has no valid total_balance"))?;
    Ok(QuotaUsageSummary {
        used: None,
        limit: None,
        remaining: Some(balance.0),
        currency: balance.1,
        raw_unit: false,
        scale: None,
    })
}

// Sub2API /v1/usage returns the account wallet even when it cannot load the
// key's dashboard statistics. The key's lifetime spend and a refillable
// wallet are independent. Their sum is not a spending limit.
fn sub2api_wallet_usage(value: &serde_json::Value) -> anyhow::Result<QuotaUsageSummary> {
    anyhow::ensure!(value["isValid"] != false, "Sub2API key is invalid");
    let amount = |v: &serde_json::Value| json_f64(v).filter(|n| n.is_finite() && *n >= 0.0);
    let remaining = amount(&value["balance"]).or_else(|| amount(&value["remaining"]));
    let used = value.pointer("/usage/total/actual_cost").and_then(amount);
    anyhow::ensure!(
        remaining.is_some() || used.is_some(),
        "Sub2API wallet has no valid balance or spend"
    );
    Ok(QuotaUsageSummary {
        used,
        limit: None,
        remaining,
        currency: Some("USD".to_owned()),
        raw_unit: false,
        scale: None,
    })
}

fn first_quota_value(value: &serde_json::Value, fields: &[&str]) -> Option<f64> {
    [
        "",
        "/data",
        "/quota",
        "/data/quota",
        "/usage",
        "/data/usage",
        "/usage/total",
        "/data/usage/total",
    ]
    .iter()
    .find_map(|base| {
        fields.iter().find_map(|field| {
            let pointer = if base.is_empty() {
                format!("/{field}")
            } else {
                format!("{base}/{field}")
            };
            value.pointer(&pointer).and_then(json_f64)
        })
    })
    .filter(|value| value.is_finite() && *value >= 0.0)
}

fn json_f64(value: &serde_json::Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
}
