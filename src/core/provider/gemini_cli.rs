use std::collections::BTreeSet;
use std::time::Duration;

use crate::error::ErrorReason;
use anyhow::Context;
use serde_json::{Value, json};

use super::adapter::ProviderAdapter;
use super::auth::gemini_cli::{CODE_ASSIST_BASE, GeminiCliAuthStore};
use super::{ProviderDefinition, ProviderModel, ProviderProtocol};

pub(super) const PRESET_ID: &str = "gemini-cli";
pub(super) static ADAPTER: GeminiCliAdapter = GeminiCliAdapter;
const CURATED_MODELS: &[&str] = &[
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
    "gemini-3-pro-preview",
    "gemini-3-flash-preview",
];

#[derive(Debug)]
pub(crate) struct GeminiCliAdapter;

impl ProviderAdapter for GeminiCliAdapter {
    fn protocol_for_model(&self, _def: &ProviderDefinition, _model: &str) -> ProviderProtocol {
        ProviderProtocol::GoogleGemini
    }
}

pub(crate) async fn discover_models(
    provider: &ProviderDefinition,
    client: &reqwest::Client,
    auth: &GeminiCliAuthStore,
) -> anyhow::Result<Vec<ProviderModel>> {
    let owned = provider.owned_oauth_path();
    let path = provider.oauth_credential_path().ok_or_else(|| {
        ErrorReason::LoginRequired
            .error("Gemini CLI OAuth credentials are missing; authorize the provider")
    })?;
    let is_owned = owned.as_ref() == Some(&path);
    let base = url::Url::parse(&provider.base_url).context("invalid Gemini CLI base URL")?;
    super::registry::restrict_oauth_origin(&base, CODE_ASSIST_BASE)?;
    let project = auth.project_id(&path, is_owned, client).await?;
    let token = auth.access_token(&path, is_owned, client).await?;
    let headers = GeminiCliAuthStore::build_headers(&token, "gemini")?;
    let url = base.join("/v1internal:retrieveUserQuota")?;
    let result = client
        .post(url)
        .headers(headers)
        .timeout(Duration::from_secs(20))
        .json(&json!({"project": project}))
        .send()
        .await;
    let models = match result.and_then(reqwest::Response::error_for_status) {
        Ok(response) => match response.json::<Value>().await {
            Ok(value) => quota_models(&value),
            Err(error) => {
                tracing::debug!(%error, "could not read Gemini CLI quota model list");
                Vec::new()
            }
        },
        Err(error) => {
            tracing::debug!(%error, "could not fetch Gemini CLI quota model list");
            Vec::new()
        }
    };
    if models.is_empty() {
        return Ok(CURATED_MODELS.iter().copied().map(model).collect());
    }
    Ok(models)
}

fn quota_models(document: &Value) -> Vec<ProviderModel> {
    document["buckets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|bucket| bucket["modelId"].as_str())
        .map(|id| id.strip_prefix("models/").unwrap_or(id))
        .filter(|id| !id.trim().is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(model)
        .collect()
}

fn model(id: &str) -> ProviderModel {
    let curated = CURATED_MODELS.contains(&id);
    ProviderModel {
        id: id.to_owned(),
        context_window: curated.then_some(1_048_576),
        source_context_window: curated.then_some(1_048_576),
        max_output_tokens: curated.then_some(65_536),
        supports_thinking: curated.then_some(true),
        supports_image: curated.then_some(true),
        ..ProviderModel::default()
    }
}
