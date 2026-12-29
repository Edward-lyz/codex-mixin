use std::borrow::Cow;
use std::time::Duration;

use crate::error::ErrorReason;
use anyhow::Context;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use super::adapter::{ProviderAdapter, substitute_model_in_url};
use super::auth::copilot::{API_VERSION_MODELS, CopilotAuthStore};
use super::{ProviderDefinition, ProviderModel, ProviderProtocol};

pub(super) const PRESET_ID: &str = "copilot";
pub(super) static ADAPTER: CopilotAdapter = CopilotAdapter;
const RESPONSES_PATH: &str = "/responses";
const CHAT_PATH: &str = "/chat/completions";

#[derive(Debug)]
pub(crate) struct CopilotAdapter;

impl ProviderAdapter for CopilotAdapter {
    fn responses_api_path(&self, _def: &ProviderDefinition) -> Option<&'static str> {
        Some(RESPONSES_PATH)
    }

    fn protocol_for_model(&self, def: &ProviderDefinition, model: &str) -> ProviderProtocol {
        if def.cached_models.iter().any(|entry| {
            (entry.id == model || entry.aliases.iter().any(|alias| alias == model))
                && entry.api_path.as_deref() == Some(RESPONSES_PATH)
        }) {
            ProviderProtocol::OpenAiResponses
        } else {
            ProviderProtocol::OpenAiChat
        }
    }

    fn api_url_for_model<'a>(
        &self,
        def: &ProviderDefinition,
        api_url: &'a Url,
        openai_responses_url: Option<&'a Url>,
        model: &str,
    ) -> Cow<'a, Url> {
        if self.protocol_for_model(def, model) == ProviderProtocol::OpenAiResponses
            && let Some(url) = openai_responses_url
        {
            return Cow::Borrowed(url);
        }
        substitute_model_in_url(api_url, model)
    }
}

pub(crate) async fn discover_models(
    provider: &ProviderDefinition,
    client: &reqwest::Client,
    auth: &CopilotAuthStore,
) -> anyhow::Result<Vec<ProviderModel>> {
    let path = provider.oauth_credential_path().ok_or_else(|| {
        ErrorReason::LoginRequired
            .error("Copilot OAuth credentials are missing; authorize the provider")
    })?;
    let session = auth.session(&path, client).await?;
    let headers =
        CopilotAuthStore::build_request_headers(&session.token, API_VERSION_MODELS, false, false)?;
    let response: ModelCatalog = client
        .get(format!("{}/models", session.api_base))
        .headers(headers)
        .timeout(Duration::from_secs(20))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("invalid GitHub Copilot model list")?;
    let mut models = response
        .data
        .into_iter()
        .filter_map(CatalogModel::into_provider_model)
        .collect();
    super::discovery::normalize_models(&mut models);
    Ok(models)
}

pub(super) fn request_features(body: &Value) -> (bool, bool) {
    let items = body["messages"]
        .as_array()
        .or_else(|| body["input"].as_array())
        .into_iter()
        .flatten();
    let is_agent = items.clone().any(|item| {
        matches!(item["role"].as_str(), Some("assistant" | "tool"))
            || matches!(
                item["type"].as_str(),
                Some(
                    "function_call"
                        | "function_call_output"
                        | "custom_tool_call"
                        | "custom_tool_call_output"
                )
            )
    });
    let has_vision = items
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .any(|part| matches!(part["type"].as_str(), Some("image_url" | "input_image")));
    (is_agent, has_vision)
}

#[derive(Deserialize)]
struct ModelCatalog {
    data: Vec<CatalogModel>,
}

#[derive(Deserialize)]
struct CatalogModel {
    id: String,
    name: Option<String>,
    capabilities: Option<Capabilities>,
    #[serde(default)]
    supported_endpoints: Vec<String>,
}

#[derive(Default, Deserialize)]
struct Capabilities {
    #[serde(rename = "type")]
    kind: Option<String>,
    limits: Option<Limits>,
    supports: Option<Supports>,
}

#[derive(Default, Deserialize)]
struct Limits {
    max_context_window_tokens: Option<u64>,
    max_output_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct Supports {
    vision: Option<bool>,
}

impl CatalogModel {
    fn into_provider_model(self) -> Option<ProviderModel> {
        let capabilities = self.capabilities.unwrap_or_default();
        if capabilities
            .kind
            .as_deref()
            .is_some_and(|kind| kind != "chat")
        {
            return None;
        }
        let limits = capabilities.limits.unwrap_or_default();
        let supports_endpoint = |path| {
            self.supported_endpoints
                .iter()
                .any(|endpoint| endpoint == path)
        };
        let responses_only = supports_endpoint(RESPONSES_PATH) && !supports_endpoint(CHAT_PATH);
        Some(ProviderModel {
            id: self.id,
            display_name: self.name,
            context_window: limits.max_context_window_tokens,
            source_context_window: limits.max_context_window_tokens,
            max_output_tokens: limits.max_output_tokens,
            supports_image: capabilities.supports.and_then(|supports| supports.vision),
            protocol: responses_only.then_some(ProviderProtocol::OpenAiResponses),
            api_path: responses_only.then(|| RESPONSES_PATH.to_owned()),
            ..ProviderModel::default()
        })
    }
}
