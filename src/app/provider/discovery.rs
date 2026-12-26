use std::collections::HashSet;
use std::time::Duration;

use crate::anthropic::ModelsResponse;
use crate::config::GatewayConfig;
use crate::provider::capabilities::ProviderCapabilities;
use crate::provider::{
    ModelDiscoveryChanges, ProviderModelSource, ProviderProtocol, ProviderQuotaParser,
    ProviderRegistry, discover_provider_models, fetch_provider_quota_usage_with_parser,
    redact_provider_error,
};
use anyhow::Context;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use super::{
    DiscoveredQuota, commit_discovered_models, normalize_base_url, provider_for_refresh,
    record_refresh_failure,
};
use crate::provider::QuotaUsageSummary;

const CUSTOM_PROTOCOL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq)]
pub struct DiscoveredQuotaEndpoint {
    pub url: reqwest::Url,
    pub parser: ProviderQuotaParser,
    pub currency: Option<String>,
    pub usage: QuotaUsageSummary,
}

fn quota_candidate_rank(usage: &QuotaUsageSummary) -> u8 {
    // Prefer endpoints that expose a limit or remaining balance, without
    // demoting an exhausted key-level quota (limit/remaining == 0) below an
    // account-wide fallback later in the candidate list.
    if usage.limit.is_some() || usage.remaining.is_some() {
        1
    } else {
        0
    }
}

pub async fn discover_custom_quota(
    _client: &reqwest::Client,
    provider: &crate::provider::ProviderDefinition,
) -> anyhow::Result<Option<DiscoveredQuotaEndpoint>> {
    let registry = ProviderRegistry::new(vec![provider.clone()])?;
    let runtime = registry
        .provider(&provider.id)
        .ok_or_else(|| anyhow::anyhow!("provider registry omitted provider {}", provider.id))?;
    let candidates = custom_quota_candidate_urls(&provider.base_url)?;
    let probes = stream::iter(candidates.into_iter().map(|(scope_rank, path_index, url)| {
        let runtime = &runtime;
        async move {
            let (usage, value) = fetch_provider_quota_usage_with_parser(
                runtime,
                &url,
                ProviderQuotaParser::Generic,
                Some(Duration::from_secs(5)),
            )
            .await
            .ok()?;
            let currency = if usage.raw_unit {
                None
            } else {
                usage.currency.clone().or_else(|| quota_currency(&value))
            };
            let rank = quota_candidate_rank(&usage);
            Some((
                rank,
                scope_rank,
                path_index,
                DiscoveredQuotaEndpoint {
                    url,
                    parser: ProviderQuotaParser::Generic,
                    currency,
                    usage,
                },
            ))
        }
    }))
    .buffer_unordered(6)
    .filter_map(|result| async move { result });
    tokio::pin!(probes);
    let mut best: Option<(u8, u8, usize, DiscoveredQuotaEndpoint)> = None;
    let _ = tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(candidate) = probes.next().await {
            let better = best.as_ref().is_none_or(|current| {
                (
                    candidate.0,
                    std::cmp::Reverse(candidate.1),
                    std::cmp::Reverse(candidate.2),
                ) > (
                    current.0,
                    std::cmp::Reverse(current.1),
                    std::cmp::Reverse(current.2),
                )
            });
            if better {
                let is_top_rank = candidate.0 == 1 && candidate.1 == 0 && candidate.2 == 0;
                best = Some(candidate);
                // (rank 1, scoped, first path) is the best possible tuple, so a
                // hanging lower-ranked candidate cannot improve it; stop instead
                // of stalling refresh until the 8s discovery budget expires.
                if is_top_rank {
                    break;
                }
            }
        }
    })
    .await;
    Ok(best.map(|(_, _, _, endpoint)| endpoint))
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderRefreshResult {
    pub changes: ModelDiscoveryChanges,
    pub model_count: usize,
    pub quota_url: Option<reqwest::Url>,
}

/// Fetches, annotates, and commits one provider's model catalog.
/// A failed fetch is recorded against the same provider snapshot before the
/// original discovery error is returned.
pub async fn refresh_provider_models(id: &str) -> anyhow::Result<ProviderRefreshResult> {
    let provider = provider_for_refresh(id)?;
    if let Some(plugin_id) = provider.native_plugin_id.as_deref() {
        let model_count =
            crate::application::native_plugins::sync_provider_plugin(plugin_id).await?;
        return Ok(ProviderRefreshResult {
            changes: ModelDiscoveryChanges::default(),
            model_count,
            quota_url: None,
        });
    }
    static DISCOVERY_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let client = match DISCOVERY_CLIENT.get() {
        Some(client) => client.clone(),
        None => {
            let client = crate::platform::proxy::auto_proxy(reqwest::Client::builder())
                .timeout(Duration::from_secs(30))
                .build()?;
            let _ = DISCOVERY_CLIENT.set(client.clone());
            client
        }
    };
    let quota_client = client.clone();
    let quota_provider = provider.clone();
    let quota_probe = async move {
        if quota_provider.preset_id.as_deref() == Some("custom")
            && quota_provider.quota_url.is_none()
        {
            discover_custom_quota(&quota_client, &quota_provider).await
        } else {
            Ok(None)
        }
    };
    // The catalog request may need the official ECH transport; quota probing
    // keeps the plain client it was built with. Building the ECH client inside
    // this future keeps a construction failure on the same recorded
    // refresh-failure path as a failed catalog request.
    let discovery_base_client = client.clone();
    let discovery_provider = provider.clone();
    let discovery = async move {
        if discovery_provider.preset_id.as_deref() == Some("openai") {
            let catalog =
                crate::application::ech::fetch_openai_account_resource(&discovery_provider, true)
                    .await?;
            return crate::provider::official_models_from_catalog(&catalog);
        }
        let discovery_client = crate::ech::provider_http_client(
            &discovery_base_client,
            &reqwest::Url::parse(&discovery_provider.base_url)?,
            Duration::from_secs(30),
            Some(&discovery_provider.id),
        )
        .await?;
        discover_provider_models(&discovery_client, &discovery_provider).await
    };
    let (models, discovered_quota) = tokio::join!(discovery, quota_probe);
    let discovered_quota = match discovered_quota {
        Ok(discovered) => discovered,
        Err(error) => {
            tracing::warn!(
                provider_id = provider.id,
                error = %redact_provider_error(&provider, &format!("{error:#}")),
                "custom quota discovery failed"
            );
            None
        }
    };
    let quota = discovered_quota.as_ref().map(|quota| DiscoveredQuota {
        url: quota.url.to_string(),
        parser: quota.parser,
        currency: quota.currency.clone(),
    });
    let models = match models {
        Ok(models) => models,
        Err(error) => {
            let stored_error = redact_provider_error(&provider, &format!("{error:#}"));
            record_refresh_failure(id, &provider, stored_error, quota.as_ref())?;
            return Err(error);
        }
    };
    let runtime_config = GatewayConfig::from_stored_config()?;
    let capabilities = ProviderCapabilities::from_default_path(&runtime_config.providers)?;
    let mut annotated_provider = provider.clone();
    annotated_provider.cached_models = models;
    capabilities.annotate_provider(&mut annotated_provider);
    let model_count = annotated_provider.cached_models.len();
    let changes = commit_discovered_models(
        id,
        &provider,
        annotated_provider.cached_models,
        quota.as_ref(),
    )?;
    Ok(ProviderRefreshResult {
        changes,
        model_count,
        quota_url: discovered_quota.map(|quota| quota.url),
    })
}

fn custom_quota_candidate_urls(base_url: &str) -> anyhow::Result<Vec<(u8, usize, reqwest::Url)>> {
    let base = reqwest::Url::parse(base_url)?;
    let mut origin = base.clone();
    origin.set_path("/");
    origin.set_query(None);
    origin.set_fragment(None);
    let paths = [
        // New API's canonical read-only token endpoint includes the trailing slash.
        "api/usage/token/",
        "api/usage/token",
        // Sub2API exposes key-level quota, subscription, and wallet usage here.
        "v1/usage",
        "api/v1/credits",
        "v1/credits",
        "credits",
        "api/usage",
        "usage",
        "api/token/usage",
        "api/user/usage",
        "v1/dashboard/billing/usage",
        "dashboard/billing/usage",
        "api/user/self",
    ];
    let mut bases: Vec<(u8, reqwest::Url)> = Vec::new();
    if base.path() != "/" {
        let mut scoped = base;
        let path = format!("{}/", scoped.path().trim_end_matches('/'));
        scoped.set_path(&path);
        scoped.set_query(None);
        scoped.set_fragment(None);
        bases.push((0, scoped));
    }
    bases.push((1, origin));
    // Interleave scoped and origin candidates per path so slow scoped probes
    // cannot starve root-level probes within the discovery timeout, while
    // `scope_rank` still ranks scoped endpoints ahead of origin fallbacks.
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    for (path_index, path) in paths.iter().enumerate() {
        for (scope_rank, base) in &bases {
            let url = base.join(path)?;
            if seen.insert(url.as_str().to_owned()) {
                urls.push((*scope_rank, path_index, url));
            }
        }
    }
    Ok(urls)
}

fn quota_currency(value: &serde_json::Value) -> Option<String> {
    [
        "/currency",
        "/unit",
        "/data/currency",
        "/data/unit",
        "/quota/currency",
        "/quota/unit",
        "/data/quota/currency",
        "/data/quota/unit",
        "/usage/currency",
        "/usage/unit",
        "/data/usage/currency",
        "/data/usage/unit",
    ]
    .into_iter()
    .find_map(|pointer| value.pointer(pointer).and_then(serde_json::Value::as_str))
    .map(str::trim)
    .filter(|currency| {
        currency.len() == 3 && currency.bytes().all(|byte| byte.is_ascii_alphabetic())
    })
    .map(str::to_ascii_uppercase)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InferredCustomProviderEndpoint {
    pub base_url: String,
    pub protocol: ProviderProtocol,
    pub api_path: String,
    pub models_path: String,
    pub path_explicit: bool,
}

fn format_probe_failure(path: &str, error: &anyhow::Error) -> String {
    let is_timeout = error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_timeout)
    });
    let is_network_error = error
        .chain()
        .any(|cause| cause.downcast_ref::<reqwest::Error>().is_some());
    if is_network_error {
        let kind = if is_timeout {
            "timeout"
        } else {
            "network error"
        };
        format!("{path}: {kind}: {error:#}")
    } else {
        format!("{path}: {error:#}")
    }
}

pub fn infer_custom_provider_endpoint(
    raw_url: &str,
) -> anyhow::Result<InferredCustomProviderEndpoint> {
    let normalized = normalize_base_url(raw_url.to_owned())?;
    let mut url = reqwest::Url::parse(&normalized)?;
    anyhow::ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "custom provider URL must not contain a query or fragment"
    );
    let path = url.path().trim_end_matches('/').to_owned();
    let candidates = [
        (
            "/v1/chat/completions",
            ProviderProtocol::OpenAiChat,
            "/v1/chat/completions",
            "/v1/models",
        ),
        (
            "/chat/completions",
            ProviderProtocol::OpenAiChat,
            "/chat/completions",
            "/models",
        ),
        (
            "/v1/messages",
            ProviderProtocol::AnthropicMessages,
            "/v1/messages",
            "/v1/models",
        ),
        (
            "/messages",
            ProviderProtocol::AnthropicMessages,
            "/messages",
            "/models",
        ),
        (
            "/v1/responses",
            ProviderProtocol::OpenAiResponses,
            "/v1/responses",
            "/v1/models",
        ),
        (
            "/responses",
            ProviderProtocol::OpenAiResponses,
            "/responses",
            "/models",
        ),
    ];
    let matched = candidates
        .iter()
        .find_map(|(suffix, protocol, api_path, models_path)| {
            path.strip_suffix(suffix).map(|base_path| {
                (
                    base_path.to_owned(),
                    *protocol,
                    (*api_path).to_owned(),
                    (*models_path).to_owned(),
                    true,
                )
            })
        });
    let (base_path, protocol, api_path, models_path, path_explicit) =
        matched.unwrap_or_else(|| {
            let base_path = path.to_owned();
            (
                base_path,
                // Prefer the standard Responses API until the /v1/models gate
                // confirms that protocol probing is safe to continue.
                ProviderProtocol::OpenAiResponses,
                "/v1/responses".to_owned(),
                "/v1/models".to_owned(),
                false,
            )
        });
    url.set_path(if base_path.is_empty() {
        "/"
    } else {
        &base_path
    });
    let base_url = url.to_string().trim_end_matches('/').to_owned();
    Ok(InferredCustomProviderEndpoint {
        base_url,
        protocol,
        api_path,
        models_path,
        path_explicit,
    })
}

pub async fn detect_custom_provider_protocol(
    provider: &crate::provider::ProviderDefinition,
) -> anyhow::Result<Option<InferredCustomProviderEndpoint>> {
    tokio::time::timeout(
        CUSTOM_PROTOCOL_PROBE_TIMEOUT,
        detect_custom_provider_protocol_inner(provider),
    )
    .await
    .map_err(|_| anyhow::anyhow!("custom provider protocol detection timed out after 5 seconds"))?
}

async fn detect_custom_provider_protocol_inner(
    provider: &crate::provider::ProviderDefinition,
) -> anyhow::Result<Option<InferredCustomProviderEndpoint>> {
    let registry = ProviderRegistry::new(vec![provider.clone()])?;
    let runtime = registry
        .provider(&provider.id)
        .ok_or_else(|| anyhow::anyhow!("provider registry omitted provider {}", provider.id))?;
    let client = crate::platform::proxy::auto_proxy(reqwest::Client::builder()).build()?;
    let mut failures = Vec::new();
    let mut found_models_endpoint = false;
    for (models_path, versioned) in [("/v1/models", true), ("/models", false)] {
        let models_url = match endpoint_join(&provider.base_url, models_path) {
            Ok(url) => url,
            Err(error) => {
                failures.push(format_probe_failure(models_path, &error));
                continue;
            }
        };
        let model_id = match probe_custom_models_endpoint(&client, runtime, models_url).await {
            Ok(model_id) => model_id,
            Err(error) => {
                failures.push(format_probe_failure(models_path, &error));
                continue;
            }
        };
        found_models_endpoint = true;
        for (protocol, api_path, body) in
            custom_protocol_probe_candidates(versioned, model_id.as_deref())
        {
            let url = match endpoint_join(&provider.base_url, api_path) {
                Ok(url) => url,
                Err(error) => {
                    failures.push(format_probe_failure(api_path, &error));
                    continue;
                }
            };
            match protocol_endpoint_available(&client, runtime, protocol, url, &body).await {
                Ok(()) => {
                    return Ok(Some(InferredCustomProviderEndpoint {
                        base_url: provider.base_url.clone(),
                        protocol,
                        api_path: api_path.to_owned(),
                        models_path: models_path.to_owned(),
                        path_explicit: false,
                    }));
                }
                Err(error) => failures.push(format_probe_failure(api_path, &error)),
            }
        }
    }

    let heading = if found_models_endpoint {
        "custom provider models endpoint is valid, but automatic protocol detection failed"
    } else {
        "custom provider automatic discovery found neither a valid /v1/models nor /models endpoint"
    };
    let details = failures.join("; ");
    let error = if details.is_empty() {
        heading.to_owned()
    } else {
        format!("{heading}: {details}")
    };
    anyhow::bail!("{}", redact_provider_error(provider, &error));
}

fn custom_protocol_probe_candidates(
    versioned: bool,
    model_id: Option<&str>,
) -> [(ProviderProtocol, &'static str, serde_json::Value); 3] {
    let (responses, messages, chat) = if versioned {
        ("/v1/responses", "/v1/messages", "/v1/chat/completions")
    } else {
        ("/responses", "/messages", "/chat/completions")
    };
    [
        (
            ProviderProtocol::OpenAiResponses,
            responses,
            protocol_probe_body(ProviderProtocol::OpenAiResponses, model_id),
        ),
        (
            ProviderProtocol::AnthropicMessages,
            messages,
            protocol_probe_body(ProviderProtocol::AnthropicMessages, model_id),
        ),
        (
            ProviderProtocol::OpenAiChat,
            chat,
            protocol_probe_body(ProviderProtocol::OpenAiChat, model_id),
        ),
    ]
}

fn protocol_probe_body(protocol: ProviderProtocol, model_id: Option<&str>) -> serde_json::Value {
    // Incomplete bodies intentionally avoid paid generation. A real endpoint
    // still answers with 4xx validation or auth errors; missing routes 404.
    let mut body = match protocol {
        ProviderProtocol::OpenAiResponses => json!({"stream": false}),
        ProviderProtocol::AnthropicMessages => json!({"max_tokens": 1}),
        ProviderProtocol::OpenAiChat => json!({"stream": false}),
        ProviderProtocol::GoogleGemini => json!({"contents": []}),
    };
    if let Some(model_id) = model_id
        && let Some(object) = body.as_object_mut()
    {
        object.insert("model".to_owned(), Value::String(model_id.to_owned()));
    }
    body
}

async fn protocol_endpoint_available(
    client: &reqwest::Client,
    runtime: &crate::provider::ProviderRuntime,
    protocol: ProviderProtocol,
    url: reqwest::Url,
    body: &serde_json::Value,
) -> anyhow::Result<()> {
    let path = url.path().to_owned();
    let request = runtime
        .apply_auth_for_protocol(client.post(url), protocol)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(CUSTOM_PROTOCOL_PROBE_TIMEOUT)
        .json(body);
    let response = request
        .send()
        .await
        .with_context(|| format!("POST {path} for custom provider protocol probe"))?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let response_body = response
        .text()
        .await
        .with_context(|| format!("reading {path} protocol probe response"))?;
    if !probe_response_matches(protocol, status, &content_type, &response_body) {
        anyhow::bail!(
            "HTTP {status} ({})",
            response_summary(&content_type, &response_body)
        );
    }
    Ok(())
}

// Check for API errors without converting the catalog's token limits to f64.
// ModelsResponse must receive the original JSON, including out-of-range numbers.
#[derive(serde::Deserialize)]
struct ModelsProbeEnvelope {
    #[serde(default, rename = "data")]
    _data: serde::de::IgnoredAny,
    #[serde(flatten)]
    fields: serde_json::Map<String, Value>,
}

async fn probe_custom_models_endpoint(
    client: &reqwest::Client,
    runtime: &crate::provider::ProviderRuntime,
    url: reqwest::Url,
) -> anyhow::Result<Option<String>> {
    let path = url.path().to_owned();
    let response = runtime
        .apply_auth(client.get(url.clone()))
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .with_context(|| format!("requesting custom provider models endpoint {url}"))?;
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body = response
        .text()
        .await
        .with_context(|| format!("reading {path} models response"))?;
    let envelope = serde_json::from_str::<ModelsProbeEnvelope>(&body)
        .map(|envelope| Value::Object(envelope.fields));
    if !status.is_success() || envelope.as_ref().is_ok_and(is_json_api_error_value) {
        let summary = match &envelope {
            Ok(value) if !is_html_response(&content_type, &body) => json_response_summary(value),
            _ => response_summary(&content_type, &body),
        };
        anyhow::bail!("HTTP {} ({summary})", status.as_u16());
    }
    let models: ModelsResponse = envelope
        .and_then(|_| serde_json::from_str(&body))
        .map_err(|_| anyhow::anyhow!("HTTP {} (invalid models JSON response)", status.as_u16()))?;
    if models.data.iter().any(|model| model.id.trim().is_empty()) {
        anyhow::bail!(
            "HTTP {} (models list contains an empty model ID)",
            status.as_u16()
        );
    }
    Ok(models.data.first().map(|model| model.id.clone()))
}

pub fn protocol_probe_body_matches(
    protocol: ProviderProtocol,
    content_type: &str,
    body: &str,
) -> bool {
    if is_html_response(content_type, body) {
        return false;
    }
    let is_event_stream = content_type
        .split(';')
        .next()
        .is_some_and(|value| value.eq_ignore_ascii_case("text/event-stream"))
        || body
            .lines()
            .any(|line| line.trim_start().starts_with("data:"));
    if is_event_stream {
        return body
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("data:").map(str::trim))
            .any(|data| {
                serde_json::from_str::<Value>(data)
                    .ok()
                    .is_some_and(|value| protocol_probe_value_matches(protocol, &value))
            });
    }
    serde_json::from_str::<Value>(body)
        .ok()
        .is_some_and(|value| protocol_probe_value_matches(protocol, &value))
}

fn probe_response_matches(
    protocol: ProviderProtocol,
    status: u16,
    content_type: &str,
    body: &str,
) -> bool {
    if is_html_response(content_type, body) {
        return false;
    }
    if matches!(status, 403 | 404 | 501 | 502 | 504) {
        return false;
    }
    if status == 422 {
        return probe_missing_field_matches(protocol, body)
            || protocol_probe_body_matches(protocol, content_type, body);
    }
    protocol_probe_body_matches(protocol, content_type, body)
}

fn probe_missing_field_matches(protocol: ProviderProtocol, body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let Some(details) = value.get("detail").and_then(Value::as_array) else {
        return false;
    };
    let required_fields = match protocol {
        ProviderProtocol::OpenAiResponses => ["input", "model"].as_slice(),
        ProviderProtocol::AnthropicMessages => ["messages", "model", "max_tokens"].as_slice(),
        ProviderProtocol::OpenAiChat => ["messages", "model"].as_slice(),
        ProviderProtocol::GoogleGemini => ["contents", "model"].as_slice(),
    };
    details.iter().any(|detail| {
        let missing_type = matches!(
            detail.get("type").and_then(Value::as_str),
            Some("missing" | "value_error.missing")
        );
        let Some(location) = detail.get("loc").and_then(Value::as_array) else {
            return false;
        };
        missing_type
            && location.len() == 2
            && location[0].as_str() == Some("body")
            && location[1]
                .as_str()
                .is_some_and(|field| required_fields.contains(&field))
    })
}

fn response_summary(content_type: &str, body: &str) -> String {
    if is_html_response(content_type, body) {
        return "HTML response".to_owned();
    }
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return if body.trim().is_empty() {
            "empty response".to_owned()
        } else {
            "invalid JSON response".to_owned()
        };
    };
    json_response_summary(&value)
}

fn json_response_summary(value: &Value) -> String {
    structured_response_summary(value).unwrap_or_else(|| {
        if value.is_object() {
            "unrecognized JSON response".to_owned()
        } else {
            "unstructured response".to_owned()
        }
    })
}

fn structured_response_summary(value: &Value) -> Option<String> {
    if let Some(error) = value.get("error").and_then(Value::as_object) {
        let fields = ["type", "code", "message"]
            .into_iter()
            .filter_map(|field| {
                error
                    .get(field)
                    .and_then(scalar_value_text)
                    .map(|value| format!("{field}={value}"))
            })
            .collect::<Vec<_>>();
        if !fields.is_empty() {
            return Some(format!("error {}", fields.join(", ")));
        }
    }
    let details = value.get("detail").and_then(Value::as_array)?;
    let fields = details
        .iter()
        .filter_map(|detail| {
            let detail_type = detail.get("type").and_then(Value::as_str)?;
            let location = detail.get("loc").and_then(Value::as_array)?;
            let location = location
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(".");
            Some(format!("type={detail_type}, loc={location}"))
        })
        .collect::<Vec<_>>();
    if fields.is_empty() {
        None
    } else {
        Some(format!("detail [{}]", fields.join("; ")))
    }
}

fn scalar_value_text(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

fn is_html_response(content_type: &str, body: &str) -> bool {
    let trimmed = body.trim_start();
    content_type
        .split(';')
        .next()
        .is_some_and(|value| value.eq_ignore_ascii_case("text/html"))
        || trimmed.starts_with("<!doctype html")
        || trimmed.starts_with("<html")
}

fn protocol_probe_value_matches(protocol: ProviderProtocol, value: &Value) -> bool {
    if is_json_api_error_value(value) {
        return true;
    }
    let Some(object) = value.as_object() else {
        return false;
    };
    match protocol {
        ProviderProtocol::OpenAiResponses => {
            let response = object
                .get("response")
                .and_then(Value::as_object)
                .unwrap_or(object);
            response
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
                && (response.contains_key("output")
                    || response.get("object").and_then(Value::as_str) == Some("response")
                    || object
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| kind.starts_with("response.")))
        }
        ProviderProtocol::AnthropicMessages => {
            let message = object
                .get("message")
                .and_then(Value::as_object)
                .unwrap_or(object);
            message.get("type").and_then(Value::as_str) == Some("message")
                && message.contains_key("content")
        }
        ProviderProtocol::OpenAiChat => {
            object
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
                && object.contains_key("choices")
        }
        ProviderProtocol::GoogleGemini => {
            object.contains_key("candidates") || object.contains_key("usageMetadata")
        }
    }
}

fn is_json_api_error_value(value: &Value) -> bool {
    value.get("error").is_some()
        || (value.get("type").and_then(Value::as_str) == Some("error")
            && value.get("message").is_some())
}

pub fn endpoint_join(base_url: &str, path: &str) -> anyhow::Result<reqwest::Url> {
    let mut base_url = reqwest::Url::parse(base_url)?;
    let base_path = base_url.path().trim_end_matches('/');
    let path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    let endpoint_path = if base_path.is_empty()
        || base_path == "/"
        || path == base_path
        || path.starts_with(&format!("{base_path}/"))
    {
        path
    } else if let Some(base_without_version) = base_path.strip_suffix("/v1")
        && (path == "/v1" || path.starts_with("/v1/"))
    {
        format!("{base_without_version}{path}")
    } else {
        format!("{base_path}{path}")
    };
    base_url.set_path(&endpoint_path);
    Ok(base_url)
}

pub fn apply_inferred_custom_endpoint(
    provider: &mut crate::provider::ProviderDefinition,
    endpoint: InferredCustomProviderEndpoint,
) {
    provider.base_url = endpoint.base_url;
    provider.protocol = endpoint.protocol;
    provider.api_path = endpoint.api_path;
    provider.model_source = ProviderModelSource::OpenAiCompatible {
        path: endpoint.models_path,
    };
    provider.anthropic_version =
        (endpoint.protocol == ProviderProtocol::AnthropicMessages).then(|| "2023-06-01".to_owned());
}
