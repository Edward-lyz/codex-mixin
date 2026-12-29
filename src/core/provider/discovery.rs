use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use reqwest::Client;
use serde::Deserialize;

use crate::anthropic::{
    ModelInfo, ModelsResponse, is_json_api_error_value, models_response_envelope,
};
use crate::error::{ErrorReason, ReasonedError};

use super::models_dev::fetch_models_dev_catalog;
use super::resolver::{
    MetadataResolver, enrich_models_with_models_dev, fill_missing_model_fields,
    fill_model_gaps_with_resolver, provider_models_from_catalog,
};
use super::spec::{OPEN_CODE_GO_PRESET_ID, spec_for};
use super::{
    AwsSigV4AuthConfig, ProviderDefinition, ProviderModel, ProviderModelSource, ProviderRuntime,
    sign_aws_request,
};

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const DEFAULT_SELECTED_MODEL_LIMIT: usize = 10;

pub fn official_models_from_catalog(
    catalog: &serde_json::Value,
) -> anyhow::Result<Vec<ProviderModel>> {
    let models = catalog
        .get("models")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("official Codex catalog has no models array"))?;
    models
        .iter()
        .filter(|model| model.get("visibility").and_then(serde_json::Value::as_str) != Some("hide"))
        .map(|model| {
            let id = model
                .get("slug")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("official Codex model is missing slug"))?;
            let supports_image = model
                .get("input_modalities")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|modalities| {
                    modalities
                        .iter()
                        .any(|modality| modality.as_str() == Some("image"))
                });
            let supports_thinking = model
                .get("supported_reasoning_levels")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|levels| !levels.is_empty());
            let lists_tool = |name: &str| {
                model
                    .get("experimental_supported_tools")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|tools| tools.iter().any(|t| t.as_str() == Some(name)))
            };
            // Codex uses this flag to register its *client* search handler.
            // web_search_tool_type describes a result modality whose default
            // is text; it is not evidence that hosted web search is available.
            let supports_tool_search = model
                .get("supports_search_tool")
                .and_then(serde_json::Value::as_bool)
                .or_else(|| lists_tool("tool_search").then_some(true));
            let supports_web_search = model
                .get("supports_web_search")
                .and_then(serde_json::Value::as_bool)
                .or_else(|| {
                    (lists_tool("web_search") || lists_tool("web_search_preview")).then_some(true)
                });
            Ok(ProviderModel {
                id: id.to_owned(),
                display_name: model
                    .get("display_name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                description: model
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                context_window: model
                    .get("context_window")
                    .and_then(serde_json::Value::as_u64)
                    .or_else(|| {
                        model
                            .get("max_context_window")
                            .and_then(serde_json::Value::as_u64)
                    }),
                protocol: Some(super::ProviderProtocol::OpenAiResponses),
                api_path: Some("/responses".to_owned()),
                supports_image: Some(supports_image),
                supports_thinking: Some(supports_thinking),
                supports_web_search,
                supports_tool_search,
                supports_function_tools: Some(true),
                ..ProviderModel::default()
            })
        })
        .collect()
}

// Keep one raw response per provider, bounded for small gateway hosts. Matching
// the resolved headers also invalidates env-based credentials without logging them.
// Bodies are zstd-compressed: a JSON model list shrinks about 8-10x, so this
// 1 MiB cache holds the same catalogs the old 8 MiB of strings did.
const MAX_MODEL_CACHE_BYTES: usize = 1024 * 1024;
const MAX_MODEL_CACHE_ENTRIES: usize = 8;
const MODEL_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
#[derive(Clone)]
struct ModelsHttpCache {
    url: reqwest::Url,
    headers: reqwest::header::HeaderMap,
    etag: Option<reqwest::header::HeaderValue>,
    modified: Option<reqwest::header::HeaderValue>,
    /// zstd-compressed JSON body.
    body: Vec<u8>,
    fetched_at: Instant,
}

impl ModelsHttpCache {
    fn body_json(&self) -> anyhow::Result<String> {
        let raw = zstd::decode_all(self.body.as_slice())
            .context("decode cached provider model catalog")?;
        String::from_utf8(raw).context("cached provider model catalog is not UTF-8")
    }
}
static MODELS_HTTP_CACHE: OnceLock<Mutex<HashMap<String, ModelsHttpCache>>> = OnceLock::new();

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InferenceProfilesResponse {
    #[serde(default)]
    inference_profile_summaries: Vec<InferenceProfileSummary>,
    next_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InferenceProfileSummary {
    inference_profile_id: String,
    inference_profile_name: String,
    inference_profile_arn: String,
    #[serde(default)]
    models: Vec<InferenceProfileModel>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InferenceProfileModel {
    model_arn: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FoundationModelsResponse {
    #[serde(default)]
    model_summaries: Vec<FoundationModelSummary>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FoundationModelSummary {
    model_id: String,
    model_name: String,
    provider_name: String,
    #[serde(default)]
    input_modalities: Vec<String>,
}

pub fn discover_provider_models<'a>(
    client: &'a Client,
    definition: &'a ProviderDefinition,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = anyhow::Result<Vec<ProviderModel>>> + Send + 'a>,
> {
    Box::pin(discover_provider_models_inner(client, definition))
}

impl super::remote::Directory {
    pub(crate) fn into_models(self) -> Vec<ProviderModel> {
        let mut models = self
            .data
            .into_iter()
            .map(|entry| {
                let mut model = entry.model;
                // Only the remote gateway knows the vendor endpoint. Never accept
                // a path or protocol that could send a device key somewhere else.
                model.protocol = None;
                model.api_path = None;
                model.capability_probe_error = None;
                let mut model = openai_model_to_provider_model(model, false);
                model.origin = entry.origin;
                model
            })
            .collect::<Vec<_>>();
        normalize_models(&mut models);
        models
    }
}

async fn discover_provider_models_inner(
    client: &Client,
    definition: &ProviderDefinition,
) -> anyhow::Result<Vec<ProviderModel>> {
    if definition.is_remote_mixin() {
        return Ok(super::remote::Directory::fetch(definition)
            .await?
            .into_models());
    }
    if definition.preset_id.as_deref() == Some("openai") {
        // Reads the path the provider is bound to, and requires the pinned
        // account to match when the binding recorded one.
        let catalog = super::fetch_openai_account_resource(definition, true).await?;
        return official_models_from_catalog(&catalog);
    }
    let provider = ProviderRuntime::new(definition.clone(), &|name| std::env::var(name).ok())?;
    match definition.preset_id.as_deref() {
        Some(super::gemini_cli::PRESET_ID) => {
            return super::gemini_cli::discover_models(
                definition,
                client,
                &provider.auth_stores.gemini_cli,
            )
            .await;
        }
        Some(super::copilot::PRESET_ID) => {
            return super::copilot::discover_models(
                definition,
                client,
                &provider.auth_stores.copilot,
            )
            .await;
        }
        _ => {}
    }
    let native_headers = provider.native_auth_headers().await?;
    if definition.preset_id.as_deref() == Some("agy") {
        return super::agy::discover_models(client, definition, &provider).await;
    }
    if definition.preset_id.as_deref() == Some("kiro") {
        return super::kiro::discover_models(client, &provider).await;
    }
    if definition.preset_id.as_deref() == Some(super::CLAUDE_CODE_PRESET_ID) {
        return super::claude_code::discover_models(&provider).await;
    }
    match &definition.model_source {
        ProviderModelSource::Static => {
            let mut models = definition.cached_models.clone();
            // Enrich the underlying catalog values before reapplying overrides.
            for model in &mut models {
                if definition.model_context_overrides.contains_key(&model.id) {
                    model.context_window = model.source_context_window;
                }
            }
            enrich_from_models_dev(
                client,
                definition,
                &mut models,
                enrich_models_with_models_dev,
            )
            .await;
            Ok(models)
        }
        ProviderModelSource::OpenAiCompatible { .. } => {
            discover_openai_models(client, definition, &provider).await
        }
        ProviderModelSource::BaiduOneApi => {
            super::baidu::discovery::discover_baidu_models(
                client,
                definition,
                &provider,
                native_headers.as_ref(),
            )
            .await
        }
        ProviderModelSource::AwsBedrock => discover_aws_bedrock_models(client, definition).await,
    }
}

async fn discover_aws_bedrock_models(
    client: &Client,
    definition: &ProviderDefinition,
) -> anyhow::Result<Vec<ProviderModel>> {
    let mantle_auth = definition
        .auth
        .aws_sigv4
        .as_ref()
        .context("AWS Bedrock model discovery requires SigV4 credentials")?;
    let mut control_auth = mantle_auth.clone();
    control_auth.service = "bedrock".to_owned();
    let base_url = format!("https://bedrock.{}.amazonaws.com", control_auth.region);
    let mut models = Vec::new();
    models.extend(
        fetch_inference_profiles(client, &base_url, &control_auth, "APPLICATION", true).await?,
    );
    models.extend(
        fetch_inference_profiles(client, &base_url, &control_auth, "SYSTEM_DEFINED", false).await?,
    );
    models.extend(fetch_foundation_models(client, &base_url, &control_auth).await?);
    enrich_from_models_dev(client, definition, &mut models, enrich_bedrock_models).await;
    normalize_models(&mut models);
    Ok(models)
}

async fn fetch_inference_profiles(
    client: &Client,
    base_url: &str,
    auth: &AwsSigV4AuthConfig,
    profile_type: &str,
    use_arn: bool,
) -> anyhow::Result<Vec<ProviderModel>> {
    let mut models = Vec::new();
    let mut next_token: Option<String> = None;
    loop {
        let mut request = client
            .get(format!("{base_url}/inference-profiles"))
            .query(&[("typeEquals", profile_type)])
            .build()?;
        if let Some(token) = &next_token {
            request
                .url_mut()
                .query_pairs_mut()
                .append_pair("nextToken", token);
        }
        sign_aws_request(
            &mut request,
            auth,
            EMPTY_SHA256.to_owned(),
            SystemTime::now(),
        )?;
        let response = client.execute(request).await?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!(ErrorReason::from_status(status).error(format!(
                "AWS Bedrock {profile_type} inference profiles returned {status}"
            )));
        }
        let body = response.text().await?;
        let page: InferenceProfilesResponse = serde_json::from_str(&body)
            .context("AWS Bedrock inference profiles returned invalid JSON")?;
        next_token.clone_from(&page.next_token);
        models.extend(inference_profile_models(page, use_arn));
        if next_token.is_none() {
            break;
        }
    }
    Ok(models)
}

fn inference_profile_models(page: InferenceProfilesResponse, use_arn: bool) -> Vec<ProviderModel> {
    page.inference_profile_summaries
        .into_iter()
        .map(|profile| {
            let id = if use_arn {
                profile.inference_profile_arn
            } else {
                profile.inference_profile_id
            };
            let aliases = profile
                .models
                .into_iter()
                .filter_map(|model| model.model_arn.rsplit('/').next().map(str::to_owned))
                .collect();
            bedrock_discovered_model(id, profile.inference_profile_name, aliases, None)
        })
        .collect()
}

async fn fetch_foundation_models(
    client: &Client,
    base_url: &str,
    auth: &AwsSigV4AuthConfig,
) -> anyhow::Result<Vec<ProviderModel>> {
    let mut request = client
        .get(format!("{base_url}/foundation-models"))
        .build()?;
    sign_aws_request(
        &mut request,
        auth,
        EMPTY_SHA256.to_owned(),
        SystemTime::now(),
    )?;
    let response = client.execute(request).await?;
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!(
            ErrorReason::from_status(status)
                .error(format!("AWS Bedrock foundation models returned {status}"))
        );
    }
    let body = response.text().await?;
    let response: FoundationModelsResponse = serde_json::from_str(&body)
        .context("AWS Bedrock foundation models returned invalid JSON")?;
    Ok(foundation_model_entries(response))
}

fn foundation_model_entries(response: FoundationModelsResponse) -> Vec<ProviderModel> {
    response
        .model_summaries
        .into_iter()
        .map(|model| {
            let supports_image = model
                .input_modalities
                .iter()
                .any(|modality| modality.eq_ignore_ascii_case("IMAGE"));
            bedrock_discovered_model(
                model.model_id,
                format!("{} {}", model.provider_name, model.model_name),
                Vec::new(),
                Some(supports_image),
            )
        })
        .collect()
}

fn bedrock_discovered_model(
    id: String,
    display_name: String,
    aliases: Vec<String>,
    supports_image: Option<bool>,
) -> ProviderModel {
    ProviderModel {
        id,
        aliases,
        display_name: Some(display_name),
        // The Bedrock control plane does not report reasoning or tool
        // support; models.dev enrichment and family hints fill those in.
        supports_image,
        supports_web_search: Some(false),
        supports_tool_search: Some(false),
        ..ProviderModel::default()
    }
}

fn enrich_bedrock_models(models: &mut [ProviderModel], metadata: &HashMap<String, ProviderModel>) {
    for model in models {
        if let Some(source) = bedrock_metadata_for(model, metadata) {
            fill_missing_model_fields(model, source);
        }
    }
}

fn bedrock_metadata_for<'metadata>(
    model: &ProviderModel,
    metadata: &'metadata HashMap<String, ProviderModel>,
) -> Option<&'metadata ProviderModel> {
    std::iter::once(model.id.as_str())
        .chain(model.aliases.iter().map(String::as_str))
        .find_map(|key| lookup_without_region_prefix(metadata, key))
}

/// Cross-region inference ids ("us.anthropic. ...") wrap the foundation model
/// id that models.dev catalogs.
fn lookup_without_region_prefix<'metadata>(
    metadata: &'metadata HashMap<String, ProviderModel>,
    key: &str,
) -> Option<&'metadata ProviderModel> {
    if let Some(found) = metadata.get(key) {
        return Some(found);
    }
    let (prefix, rest) = key.split_once('.')?;
    if matches!(prefix, "us" | "eu" | "apac" | "jp" | "au" | "ca" | "global") {
        metadata.get(rest)
    } else {
        None
    }
}

async fn discover_openai_models(
    client: &Client,
    definition: &ProviderDefinition,
    provider: &ProviderRuntime,
) -> anyhow::Result<Vec<ProviderModel>> {
    let models = if definition.preset_id.as_deref() == Some("chatgpt-api") {
        fetch_chatgpt_api_catalog(client, provider).await?
    } else {
        fetch_openai_catalog(client, provider).await?
    };
    let mut models = models
        .data
        .into_iter()
        .map(|model| {
            openai_model_to_provider_model(
                model,
                definition.preset_id.as_deref() == Some("openrouter"),
            )
        })
        .collect::<Vec<_>>();
    normalize_models(&mut models);
    enrich_from_models_dev(
        client,
        definition,
        &mut models,
        enrich_models_with_models_dev,
    )
    .await;
    normalize_models(&mut models);
    Ok(models)
}

async fn fetch_chatgpt_api_catalog(
    client: &Client,
    provider: &ProviderRuntime,
) -> anyhow::Result<ModelsResponse> {
    let url = provider
        .models_url()
        .context("provider models URL is not configured")?
        .clone();
    let headers = provider.chatgpt_api_headers(client, &url, false).await?;
    let response = client.get(url.clone()).headers(headers).send().await?;
    let response = if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        let headers = provider.chatgpt_api_headers(client, &url, true).await?;
        client.get(url).headers(headers).send().await?
    } else {
        response
    };
    response
        .error_for_status()?
        .json()
        .await
        .context("ChatGPT API returned an invalid models catalog")
}

async fn fetch_openai_catalog(
    client: &Client,
    provider: &ProviderRuntime,
) -> anyhow::Result<ModelsResponse> {
    let url = provider
        .models_url()
        .context("provider models URL is not configured")?
        .clone();
    let mut request = provider.apply_auth(client.get(url)).build()?;
    let request_headers = request.headers().clone();
    let request_url = request.url().clone();
    let cache = MODELS_HTTP_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let cached = {
        let entries = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("models HTTP cache lock poisoned"))?;
        entries
            .get(provider.id())
            .filter(|entry| {
                entry.url == request_url
                    && entry.headers == request_headers
                    && entry.fetched_at.elapsed() < MODEL_CACHE_TTL
            })
            .cloned()
    };
    if let Some(entry) = &cached {
        if let Some(etag) = &entry.etag {
            request
                .headers_mut()
                .insert(reqwest::header::IF_NONE_MATCH, etag.clone());
        } else if let Some(modified) = &entry.modified {
            request
                .headers_mut()
                .insert(reqwest::header::IF_MODIFIED_SINCE, modified.clone());
        }
    }
    let response = client
        .execute(request)
        .await
        .map_err(reqwest::Error::without_url)?;
    let status = response.status();
    let response_headers = response.headers().clone();
    let body = if status == reqwest::StatusCode::NOT_MODIFIED {
        let entry =
            cached.context("models endpoint returned 304 without a matching cached response")?;
        tracing::info!(
            event = "provider_models_not_modified",
            provider_id = provider.id(),
            status = 304,
            "provider catalog unchanged; cached body reused"
        );
        entry.body_json()?
    } else {
        if !status.is_success() {
            // Never put a relay's free-form error body into the CLI, progress
            // stream, stored refresh error or clipboard. Preserve correlation
            // headers, bounded to a short identifier rather than arbitrary text.
            const MAX_TRACE_ID_BYTES: usize = 128;
            let ids = ["x-request-id", "request-id", "x-trace-id", "traceparent"]
                .into_iter()
                .filter_map(|name| Some((name, response_headers.get(name)?.to_str().ok()?)))
                .filter(|&(_, id)| {
                    !id.is_empty()
                        && id.len() <= MAX_TRACE_ID_BYTES
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                        && redact_provider_error(provider.definition(), id) == id
                });
            let mut diagnostic = format!("HTTP {status}");
            for (name, id) in ids {
                diagnostic.push_str(&format!(" {name}={id}"));
            }
            anyhow::bail!(ReasonedError {
                reason: ErrorReason::from_status(status),
                message: format!(
                    "provider {} models endpoint returned {diagnostic}",
                    provider.id()
                ),
                diagnostic: Some(diagnostic),
            });
        }
        response.text().await.map_err(reqwest::Error::without_url)?
    };
    // Reject error envelopes before replacing the HTTP cache or publishing
    // an incomplete catalog that could disable the user's existing routes.
    let envelope = models_response_envelope(&body)
        .context("provider models endpoint returned invalid JSON")?;
    if is_json_api_error_value(&envelope) {
        let code = envelope
            .pointer("/error/code")
            .and_then(serde_json::Value::as_str)
            .map(|code| format!(" ({})", redact_provider_error(provider.definition(), code)))
            .unwrap_or_default();
        anyhow::bail!(
            "provider {} models endpoint returned an API error{code}",
            provider.id()
        );
    }
    let models: ModelsResponse =
        serde_json::from_str(&body).context("provider models endpoint returned invalid JSON")?;
    if status != reqwest::StatusCode::NOT_MODIFIED {
        let etag = response_headers.get(reqwest::header::ETAG).cloned();
        let modified = response_headers
            .get(reqwest::header::LAST_MODIFIED)
            .cloned();
        let no_store = response_headers
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(',')
                    .any(|directive| directive.trim().eq_ignore_ascii_case("no-store"))
            });
        let mut entries = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("models HTTP cache lock poisoned"))?;
        entries.remove(provider.id());
        let compressed = zstd::encode_all(body.as_bytes(), 1)
            .ok()
            .filter(|body| body.len() <= MAX_MODEL_CACHE_BYTES);
        if !no_store
            && (etag.is_some() || modified.is_some())
            && let Some(body) = compressed
        {
            if entries.len() >= MAX_MODEL_CACHE_ENTRIES
                || entries
                    .values()
                    .map(|entry| entry.body.len())
                    .sum::<usize>()
                    + body.len()
                    > MAX_MODEL_CACHE_BYTES
            {
                entries.clear();
            }
            entries.insert(
                provider.id().to_owned(),
                ModelsHttpCache {
                    url: request_url,
                    headers: request_headers,
                    etag,
                    modified,
                    body,
                    fetched_at: Instant::now(),
                },
            );
        }
        tracing::info!(
            event = "provider_models_downloaded",
            provider_id = provider.id(),
            status = status.as_u16(),
            "provider model catalog downloaded"
        );
    }
    Ok(models)
}

fn models_dev_provider_for(definition: &ProviderDefinition) -> Option<&'static str> {
    if let Some(provider) = spec_for(definition.preset_id.as_deref()).models_dev_provider {
        return Some(provider);
    }
    // OpenCode Go providers configured before preset stamping carry the id only.
    (definition.id == OPEN_CODE_GO_PRESET_ID).then_some(OPEN_CODE_GO_PRESET_ID)
}

/// Complete missing model limits and capabilities from models.dev.
///
/// Providers with a direct models.dev mapping get exact-id enrichment first;
/// every provider then falls through to the fuzzy resolver so custom or
/// renamed upstream ids still pick up their model family's metadata. When the
/// live catalog fetch fails, the locally cached copy (refresh-metadata) keeps
/// the fuzzy pass working offline.
pub(super) async fn enrich_from_models_dev(
    client: &Client,
    definition: &ProviderDefinition,
    models: &mut [ProviderModel],
    enrich_exact: fn(&mut [ProviderModel], &HashMap<String, ProviderModel>),
) {
    let resolver = match fetch_models_dev_catalog(client).await {
        Ok(catalog) => {
            if let Some(models_dev_provider) = models_dev_provider_for(definition) {
                match provider_models_from_catalog(&catalog, models_dev_provider) {
                    Some(metadata) => enrich_exact(models, &metadata),
                    None => tracing::warn!(
                        provider_id = %definition.id,
                        models_dev_provider,
                        "models.dev catalog does not include the mapped provider"
                    ),
                }
            }
            MetadataResolver::from_catalog(&catalog)
        }
        Err(error) => {
            tracing::warn!(
                provider_id = %definition.id,
                error = %format!("{error:#}"),
                "failed to fetch the models.dev catalog; falling back to the local cache"
            );
            MetadataResolver::from_default_files().unwrap_or_else(|_| MetadataResolver::empty())
        }
    };
    fill_model_gaps_with_resolver(&resolver, models);
}

fn openai_model_to_provider_model(model: ModelInfo, is_openrouter: bool) -> ProviderModel {
    let (supports_image, supports_thinking, supports_web_search, supports_function_tools) =
        if is_openrouter {
            let supports_parameter = |parameter| {
                model
                    .supported_parameters
                    .iter()
                    .any(|supported| supported == parameter)
            };
            let parameters_declared = !model.supported_parameters.is_empty();
            (
                model.supports_image.or_else(|| {
                    model.architecture.as_ref().map(|architecture| {
                        architecture
                            .input_modalities
                            .iter()
                            .any(|modality| modality.eq_ignore_ascii_case("image"))
                    })
                }),
                model.supports_thinking.or_else(|| {
                    (parameters_declared || model.reasoning.is_some())
                        .then(|| supports_parameter("reasoning") || model.reasoning.is_some())
                }),
                model.supports_web_search.or_else(|| {
                    parameters_declared.then(|| supports_parameter("web_search_options"))
                }),
                model
                    .supports_function_tools
                    .or_else(|| parameters_declared.then(|| supports_parameter("tools"))),
            )
        } else {
            (
                model.supports_image,
                model.supports_thinking,
                model.supports_web_search,
                model.supports_function_tools,
            )
        };
    ProviderModel {
        id: model.id,
        origin: None,
        aliases: Vec::new(),
        manually_added: false,
        display_name: model.display_name,
        description: model.description,
        ratio: model.ratio,
        price_type: model.price_type,
        context_window: model.context_window,
        source_context_window: model.context_window,
        max_output_tokens: model.max_output_tokens,
        protocol: model.protocol,
        api_path: model.api_path,
        supports_image,
        supports_thinking,
        supports_web_search,
        supports_tool_search: model.supports_tool_search,
        supports_function_tools,
        capability_probe_error: model.capability_probe_error,
        capabilities_probed_at_ms: model.capabilities_probed_at_ms,
    }
}

pub const AUTO_SELECT_NEW_MODEL_LIMIT: usize = 10;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelDiscoveryChanges {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub auto_selected: Vec<String>,
    pub updated: Vec<String>,
}

pub fn apply_discovered_models(
    provider: &mut ProviderDefinition,
    mut models: Vec<ProviderModel>,
) -> anyhow::Result<ModelDiscoveryChanges> {
    let discovered_ids = models
        .iter()
        .map(|model| model.id.clone())
        .collect::<HashSet<_>>();
    models.extend(
        provider
            .cached_models
            .iter()
            .filter(|model| model.manually_added && !discovered_ids.contains(&model.id))
            .cloned(),
    );
    normalize_models(&mut models);
    let available_models = models
        .iter()
        .map(|model| model.id.clone())
        .collect::<HashSet<_>>();
    let preserve_selection = provider.is_default_account_binding()
        || provider.model_selection == super::ModelSelectionMode::All;
    if provider.preset_id.as_deref() == Some("agy") && !preserve_selection {
        let alias_to_base = models
            .iter()
            .flat_map(|model| {
                model
                    .aliases
                    .iter()
                    .map(|alias| (alias.as_str(), model.id.as_str()))
            })
            .collect::<HashMap<_, _>>();
        let mut migrated = Vec::with_capacity(provider.selected_models.len());
        let mut seen = HashSet::with_capacity(provider.selected_models.len());
        for selected in &provider.selected_models {
            let target = if available_models.contains(selected.as_str()) {
                selected.clone()
            } else if let Some(&base) = alias_to_base.get(selected.as_str()) {
                base.to_owned()
            } else {
                selected.clone()
            };
            if seen.insert(target.clone()) {
                migrated.push(target);
            }
        }
        provider.selected_models = migrated;
        // Other persisted model references must follow the folded ids before
        // the context override loop and validation read them.
        if let Some(policy) = provider.quota_warmup.as_mut()
            && let Some(model) = policy.model.as_deref()
            && let Some(base) = alias_to_base.get(model)
        {
            policy.model = Some((*base).to_owned());
        }
        if let Some(model) = provider.codex_thread_title_model.as_deref()
            && let Some(base) = alias_to_base.get(model)
        {
            provider.codex_thread_title_model = Some((*base).to_owned());
        }
        if let Some(model) = provider.auto_review_model.as_deref()
            && let Some(base) = alias_to_base.get(model)
        {
            provider.auto_review_model = Some((*base).to_owned());
        }
        if !provider.model_context_overrides.is_empty() {
            let overrides = std::mem::take(&mut provider.model_context_overrides);
            provider.model_context_overrides = overrides
                .into_iter()
                .map(|(model, window)| {
                    let model = alias_to_base
                        .get(model.as_str())
                        .map_or(model, |base| (*base).to_owned());
                    (model, window)
                })
                .collect();
        }
    }
    for model in &mut models {
        let context_override = provider.model_context_overrides.get(&model.id);
        if model.source_context_window.is_none()
            && (context_override.is_none() || discovered_ids.contains(&model.id))
        {
            model.source_context_window = model.context_window;
        }
        if let Some(&context_window) = context_override {
            model.context_window = Some(context_window);
        }
    }
    if provider.preset_id.as_deref() != Some("agy") && !preserve_selection {
        provider
            .model_context_overrides
            .retain(|model, _| available_models.contains(model.as_str()));
    }
    let first_successful_refresh = provider.models_refreshed_at_ms.is_none();
    let mut changes = ModelDiscoveryChanges::default();
    if !preserve_selection
        && first_successful_refresh
        && (provider.preset_id.as_deref() != Some("agy") || provider.selected_models.is_empty())
    {
        provider.selected_models = models
            .iter()
            .take(DEFAULT_SELECTED_MODEL_LIMIT)
            .map(|model| model.id.clone())
            .collect();
        provider.new_models.clear();
    } else {
        let previous_models = provider
            .cached_models
            .iter()
            .map(|model| (model.id.as_str(), model))
            .collect::<HashMap<_, _>>();
        changes.added = models
            .iter()
            .filter(|model| !previous_models.contains_key(model.id.as_str()))
            .map(|model| model.id.clone())
            .collect();
        changes.removed = provider
            .cached_models
            .iter()
            .filter(|model| !model.manually_added && !available_models.contains(model.id.as_str()))
            .map(|model| model.id.clone())
            .collect();
        changes.updated = models
            .iter()
            .filter(|model| {
                previous_models
                    .get(model.id.as_str())
                    .is_some_and(|previous| **previous != **model)
            })
            .map(|model| model.id.clone())
            .collect();
        if provider.preset_id.as_deref() != Some("agy") && !preserve_selection {
            provider
                .selected_models
                .retain(|model| available_models.contains(model.as_str()));
        }
        if !preserve_selection
            && provider.preset_id.as_deref() != Some("agy")
            && !provider.is_remote_mixin()
            && !changes.added.is_empty()
            && changes.added.len() < AUTO_SELECT_NEW_MODEL_LIMIT
        {
            provider
                .selected_models
                .extend(changes.added.iter().cloned());
            changes.auto_selected = changes.added.clone();
        }
        provider.new_models = changes.added.clone();
    }
    provider.cached_models = models;
    provider.model_order.apply(&mut provider.selected_models);
    provider.models_refreshed_at_ms =
        Some(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64);
    provider.models_refresh_error = None;
    provider.prune_stale_auto_review_model();
    provider.validate()?;
    Ok(changes)
}

pub fn redact_provider_error(definition: &ProviderDefinition, error: &str) -> String {
    let mut redacted = error.to_owned();
    if !definition.auth.api_key.is_empty() {
        redacted = redacted.replace(&definition.auth.api_key, "<redacted>");
    }
    if let Some(aws) = &definition.auth.aws_sigv4 {
        for secret in [
            Some(aws.access_key_id.as_str()),
            Some(aws.secret_access_key.as_str()),
            aws.session_token.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|secret| !secret.is_empty())
        {
            redacted = redacted.replace(secret, "<redacted>");
        }
    }
    redacted.chars().take(8_000).collect()
}

pub(super) fn normalize_models(models: &mut Vec<ProviderModel>) {
    models.retain(|model| !model.id.trim().is_empty());
    for model in models.iter_mut() {
        // External catalogs use zero for unknown or inapplicable token limits.
        for limit in [
            &mut model.context_window,
            &mut model.source_context_window,
            &mut model.max_output_tokens,
        ] {
            if *limit == Some(0) {
                *limit = None;
            }
        }
    }
    models.sort_by(|left, right| super::compare_model_ids(&left.id, &right.id));
    models.dedup_by(|left, right| left.id == right.id);
}
