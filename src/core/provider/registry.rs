use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use crate::error::ErrorReason;
use anyhow::{Context, ensure};
use reqwest::header::HeaderMap;
use reqwest::{RequestBuilder, Url};
use serde_json::Value;

use super::adapter::{ProviderAdapter, adapter_for};
use super::auth::chatgpt_api::ChatGptApiAuthStore;
use super::auth::copilot::{API_VERSION_CHAT, CopilotAuthStore};
use super::auth::external::resolve_custom_headers_from_env;
use super::auth::gemini_cli::GeminiCliAuthStore;
use super::endpoint::{EndpointSpec, WirePolicy};
use super::types::{
    ProviderAuthHeader, ProviderDefinition, ProviderModel, ProviderProtocol, ProviderQuotaParser,
    is_auto_review_model_id,
};

pub(super) const FUSION_MODEL_PREFIX: &str = "auto/";
const LEGACY_FUSION_MODEL_PREFIX: &str = "mixin/fusion/";
const OFFICIAL_MODEL_PREFIX: &str = "official:";

pub(super) struct ProviderAuthStores {
    pub(super) chatgpt_api: ChatGptApiAuthStore,
    pub(super) gemini_cli: GeminiCliAuthStore,
    pub(super) copilot: CopilotAuthStore,
}

impl std::fmt::Debug for ProviderAuthStores {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderAuthStores").finish_non_exhaustive()
    }
}

static OAUTH_STORES: LazyLock<Arc<ProviderAuthStores>> = LazyLock::new(|| {
    Arc::new(ProviderAuthStores {
        chatgpt_api: ChatGptApiAuthStore::new(),
        gemini_cli: GeminiCliAuthStore::new(),
        copilot: CopilotAuthStore::new(),
    })
});

#[derive(Clone, Debug)]
struct ProviderRouteTarget {
    provider_index: usize,
    upstream_model_id: String,
    model_index: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct ProviderRuntime {
    definition: ProviderDefinition,
    adapter: &'static dyn ProviderAdapter,
    api_url: Url,
    plugin_endpoints: std::collections::HashMap<String, (ProviderProtocol, Url)>,
    openai_responses_url: Option<Url>,
    models_url: Option<Url>,
    image_generation_url: Option<Url>,
    quota_url: Option<Url>,
    custom_headers: HeaderMap,
    pub(super) auth_stores: Arc<ProviderAuthStores>,
}

impl ProviderRuntime {
    pub(super) fn new(
        mut definition: ProviderDefinition,
        env_lookup: &dyn Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Self> {
        // Existing pairings predate the preset default. Upgrade only the
        // runtime copy so explicit policies and the saved config stay intact.
        if definition.is_remote_mixin()
            && definition.request_policy.session_affinity_header.is_none()
            && !definition
                .request_policy
                .request_id_headers
                .iter()
                .any(|name| name.eq_ignore_ascii_case(super::SESSION_HEADER))
        {
            definition.request_policy.session_affinity_header =
                Some(super::SESSION_HEADER.to_owned());
        }
        definition.validate()?;
        let adapter = adapter_for(&definition);
        let api_url = endpoint_url(&definition.base_url, &definition.api_path)
            .with_context(|| format!("provider {} API URL", definition.id))?;
        let openai_responses_url = adapter
            .responses_api_path(&definition)
            .map(|path| endpoint_url(&definition.base_url, path))
            .transpose()
            .with_context(|| format!("provider {} Responses URL", definition.id))?;
        let models_url = adapter
            .models_api_path(&definition)
            .map(|path| endpoint_url(&definition.base_url, path))
            .transpose()
            .with_context(|| format!("provider {} models URL", definition.id))?;
        let image_generation_url = adapter
            .image_generation_path(&definition)
            .as_deref()
            .map(|path| endpoint_url(&definition.base_url, path))
            .transpose()
            .with_context(|| format!("provider {} image generation URL", definition.id))?;
        let mut quota_url = definition
            .quota_url
            .as_deref()
            .map(Url::parse)
            .transpose()
            .with_context(|| format!("provider {} quota URL", definition.id))?;
        if definition.quota_parser == ProviderQuotaParser::OpenCodeGo {
            quota_url = super::opencode_go::usage_url(&definition, quota_url)?;
        }
        let custom_headers = if definition.enabled {
            resolve_custom_headers_from_env(
                &definition.request_policy.custom_headers_from_env,
                env_lookup,
            )
            .with_context(|| format!("provider {} custom headers", definition.id))?
        } else {
            HeaderMap::new()
        };
        let mut plugin_endpoints = std::collections::HashMap::new();
        if definition.native_plugin_id.is_some() && definition.request_policy.plugin_model_endpoints
        {
            for m in &definition.cached_models {
                if let (Some(protocol), Some(path)) = (m.protocol, m.api_path.as_deref()) {
                    anyhow::ensure!(
                        path.starts_with('/') && !path.starts_with("//") && path.len() <= 2048,
                        "invalid relative plugin model endpoint"
                    );
                    plugin_endpoints.insert(
                        m.id.clone(),
                        (protocol, endpoint_url(&definition.base_url, path)?),
                    );
                }
            }
        }
        Ok(Self {
            plugin_endpoints,
            definition,
            adapter,
            api_url,
            openai_responses_url,
            models_url,
            image_generation_url,
            quota_url,
            custom_headers,
            auth_stores: Arc::clone(&OAUTH_STORES),
        })
    }

    pub fn definition(&self) -> &ProviderDefinition {
        &self.definition
    }

    pub(crate) fn adapter(&self) -> &'static dyn ProviderAdapter {
        self.adapter
    }

    pub fn id(&self) -> &str {
        &self.definition.id
    }

    pub(crate) fn uses_code_assist_oauth(&self) -> bool {
        self.definition.preset_id.as_deref() == Some(super::gemini_cli::PRESET_ID)
    }

    pub(crate) async fn code_assist_oauth(
        &self,
        client: &reqwest::Client,
        model: &str,
        rejected: Option<&str>,
    ) -> anyhow::Result<(String, HeaderMap)> {
        restrict_oauth_origin(
            &self.api_url_for_model(model),
            super::auth::gemini_cli::CODE_ASSIST_BASE,
        )?;
        let path = self.definition.oauth_credential_path().ok_or_else(|| {
            ErrorReason::LoginRequired.error("Gemini CLI OAuth credentials are missing")
        })?;
        let owned = self.definition.owned_oauth_path().as_ref() == Some(&path);
        let auth = &self.auth_stores.gemini_cli;
        if let Some(rejected) = rejected {
            auth.invalidate(&path, rejected).await;
        }
        let project = auth.project_id(&path, owned, client).await?;
        let token = auth.access_token(&path, owned, client).await?;
        Ok((project, GeminiCliAuthStore::build_headers(&token, model)?))
    }

    pub(super) async fn chatgpt_api_headers(
        &self,
        client: &reqwest::Client,
        url: &Url,
        refreshed: bool,
    ) -> anyhow::Result<HeaderMap> {
        restrict_oauth_origin(url, "https://api.openai.com")?;
        let path = self.definition.oauth_credential_path().ok_or_else(|| {
            ErrorReason::LoginRequired.error("ChatGPT API OAuth credentials are missing")
        })?;
        let auth = &self.auth_stores.chatgpt_api;
        if refreshed {
            auth.force_refresh_headers(&path, client).await
        } else {
            auth.bearer_headers(&path, client).await
        }
    }

    pub(crate) async fn provider_http_oauth(
        &self,
        client: &reqwest::Client,
        url: Url,
        body: &Value,
        refreshed: bool,
    ) -> anyhow::Result<(Url, Option<HeaderMap>)> {
        match self.definition.preset_id.as_deref() {
            Some("chatgpt-api") => {
                let headers = self.chatgpt_api_headers(client, &url, refreshed).await?;
                Ok((url, Some(headers)))
            }
            Some(super::copilot::PRESET_ID) => {
                let (url, headers) = self.copilot_request(client, url, body, refreshed).await?;
                Ok((url, Some(headers)))
            }
            _ => Ok((url, None)),
        }
    }

    async fn copilot_request(
        &self,
        client: &reqwest::Client,
        url: Url,
        body: &Value,
        refreshed: bool,
    ) -> anyhow::Result<(Url, HeaderMap)> {
        let path = self.definition.oauth_credential_path().ok_or_else(|| {
            ErrorReason::LoginRequired.error("Copilot OAuth credentials are missing")
        })?;
        let auth = &self.auth_stores.copilot;
        if refreshed {
            auth.invalidate(&path);
        }
        let session = auth.session(&path, client).await?;
        let configured_base = Url::parse(&self.definition.base_url)?;
        let relative_path = url
            .path()
            .strip_prefix(configured_base.path().trim_end_matches('/'))
            .filter(|path| path.starts_with('/'))
            .context("Copilot model API path lies outside its configured base URL")?;
        let mut api_url = endpoint_url(&session.api_base, relative_path)?;
        api_url.set_query(url.query());
        let (is_agent, has_vision) = super::copilot::request_features(body);
        let headers = CopilotAuthStore::build_request_headers(
            &session.token,
            API_VERSION_CHAT,
            is_agent,
            has_vision,
        )?;
        Ok((api_url, headers))
    }

    pub fn display_name(&self) -> &str {
        &self.definition.display_name
    }

    pub fn protocol(&self) -> ProviderProtocol {
        self.definition.protocol
    }

    pub fn protocol_for_model(&self, model: &str) -> ProviderProtocol {
        self.plugin_endpoints.get(model).map_or_else(
            || self.adapter.protocol_for_model(&self.definition, model),
            |(protocol, _)| *protocol,
        )
    }

    pub fn api_url(&self) -> &Url {
        &self.api_url
    }

    pub fn api_url_for_model(&self, model: &str) -> Cow<'_, Url> {
        if let Some((_, url)) = self.plugin_endpoints.get(model) {
            return Cow::Borrowed(url);
        }
        self.adapter.api_url_for_model(
            &self.definition,
            &self.api_url,
            self.openai_responses_url.as_ref(),
            model,
        )
    }

    pub fn wire_policy_for_model(&self, model: &str) -> WirePolicy {
        self.adapter.wire_policy_for_model(&self.definition, model)
    }

    /// Single-source-of-truth upstream endpoint specification for `(self, model)`.
    pub fn endpoint_for_model(&self, model: &str) -> EndpointSpec<'_> {
        EndpointSpec {
            protocol: self.protocol_for_model(model),
            url: self.api_url_for_model(model),
            policy: self.wire_policy_for_model(model),
        }
    }

    /// True only if the concrete non-official route has a local client-search
    /// translator and a known working ordinary-function channel. This is a
    /// gateway feature, never evidence that the upstream has native discovery.
    pub(crate) fn bridges_client_search(&self, model: &ProviderModel) -> bool {
        self.definition.preset_id.as_deref() != Some("openai")
            && !self.definition.is_default_account_binding()
            && model.supports_function_tools == Some(true)
            && model.supports_tool_search == Some(false)
            && matches!(
                self.protocol_for_model(&model.id),
                ProviderProtocol::OpenAiResponses
                    | ProviderProtocol::OpenAiChat
                    | ProviderProtocol::AnthropicMessages
            )
    }

    /// Whether this concrete non-native route converts the client's tool declarations.
    pub(crate) fn translates_client_tools(&self, model: &str) -> bool {
        self.protocol_for_model(model) != ProviderProtocol::OpenAiResponses
            || self
                .definition()
                .cached_models
                .iter()
                .any(|m| m.id == model && self.bridges_client_search(m))
    }

    pub fn models_url(&self) -> Option<&Url> {
        self.models_url.as_ref()
    }

    pub fn image_generation_url(&self) -> Option<&Url> {
        self.image_generation_url.as_ref()
    }

    pub fn quota_url(&self) -> Option<Url> {
        let mut url = self.quota_url.clone()?;
        if !url.query_pairs().any(|(key, _)| key == "username")
            && let Some(username) = &self.definition.quota_username
        {
            url.query_pairs_mut().append_pair("username", username);
        }
        Some(url)
    }

    pub fn quota_currency(&self) -> Option<&str> {
        self.definition.quota_currency.as_deref()
    }

    pub fn quota_parser(&self) -> ProviderQuotaParser {
        self.definition.quota_parser
    }

    pub fn apply_auth(&self, request: RequestBuilder) -> RequestBuilder {
        self.apply_auth_for_protocol(request, self.protocol())
    }

    pub fn apply_auth_for_protocol(
        &self,
        request: RequestBuilder,
        protocol: ProviderProtocol,
    ) -> RequestBuilder {
        let request = match self.definition.auth.header {
            ProviderAuthHeader::AuthorizationBearer => {
                request.bearer_auth(&self.definition.auth.api_key)
            }
            ProviderAuthHeader::XApiKey => {
                request.header("x-api-key", &self.definition.auth.api_key)
            }
        };
        self.apply_protocol_headers(request, protocol)
    }

    pub fn apply_protocol_headers(
        &self,
        request: RequestBuilder,
        protocol: ProviderProtocol,
    ) -> RequestBuilder {
        let request = request.headers(self.custom_headers.clone());
        if self.definition.is_remote_mixin() {
            return request.header(super::remote::ROUTE_HEADER, "1");
        }
        if protocol == ProviderProtocol::AnthropicMessages {
            request.header(
                "anthropic-version",
                self.definition
                    .anthropic_version
                    .as_deref()
                    .unwrap_or("2023-06-01"),
            )
        } else if protocol == ProviderProtocol::GoogleGemini {
            if !self.definition.auth.api_key.trim().is_empty() {
                request.header("x-goog-api-key", &self.definition.auth.api_key)
            } else {
                request
            }
        } else {
            request
        }
    }

    pub fn aws_sigv4(&self) -> Option<&super::AwsSigV4AuthConfig> {
        self.definition.auth.aws_sigv4.as_ref()
    }

    pub fn apply_custom_headers(&self, headers: &mut HeaderMap) {
        headers.extend(self.custom_headers.clone());
    }

    pub fn apply_anthropic_beta(
        &self,
        request: RequestBuilder,
        beta: Option<&str>,
    ) -> RequestBuilder {
        match beta.filter(|value| !value.trim().is_empty()) {
            Some(value) => request.header("anthropic-beta", value),
            None => request,
        }
    }

    pub fn apply_session_affinity(
        &self,
        mut request: RequestBuilder,
        hash_key: Option<&str>,
    ) -> RequestBuilder {
        let header = self
            .definition
            .request_policy
            .session_affinity_header
            .as_deref();
        if header.is_some_and(|header| header.eq_ignore_ascii_case(super::OPENCODE_SESSION_HEADER))
        {
            // Go requires a session even for standalone calls without client
            // identity. Never combine those calls under a provider-wide ID.
            let session = hash_key
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            request = request.header(super::OPENCODE_SESSION_HEADER, session);
            if self.definition.native_plugin_id.is_none() {
                request = request.header(
                    reqwest::header::USER_AGENT,
                    concat!("codex-mixin/", env!("CARGO_PKG_VERSION")),
                );
            }
        } else if let Some(header) = header {
            if let Some(hash_key) = hash_key {
                request = request.header(header, hash_key);
            } else if self.definition.native_plugin_id.is_some() {
                let session = uuid::Uuid::new_v4().to_string();
                request = request.header(header, session);
            }
        }
        let id_headers = &self.definition.request_policy.request_id_headers;
        if !id_headers.is_empty() {
            let request_id = uuid::Uuid::new_v4().to_string();
            for header_name in id_headers {
                request = request.header(header_name, &request_id);
            }
        }
        request
    }

    pub fn uses_session_affinity(&self) -> bool {
        self.definition
            .request_policy
            .session_affinity_header
            .is_some()
    }

    pub fn uses_managed_auth_bridge(&self) -> bool {
        self.adapter.uses_managed_auth_bridge(&self.definition)
    }

    pub fn reports_usage_telemetry(&self) -> bool {
        self.adapter.reports_usage_telemetry(&self.definition)
    }

    pub fn auth_bridge_executable(&self) -> Option<&std::path::Path> {
        self.adapter.auth_bridge_executable(&self.definition)
    }

    pub fn model_supports_thinking(&self, model: &str) -> Option<bool> {
        self.definition
            .cached_models
            .iter()
            .find(|candidate| candidate.id.eq_ignore_ascii_case(model))
            .and_then(|candidate| candidate.supports_thinking)
    }

    pub fn model_supports_image(&self, model: &str) -> Option<bool> {
        self.definition
            .cached_models
            .iter()
            .find(|candidate| candidate.id.eq_ignore_ascii_case(model))
            .and_then(|candidate| candidate.supports_image)
    }

    pub fn model_max_output_tokens(&self, model: &str) -> Option<u64> {
        self.definition
            .cached_models
            .iter()
            .find(|candidate| candidate.id.eq_ignore_ascii_case(model))
            .and_then(|candidate| {
                candidate
                    .max_output_tokens
                    .filter(|output| *output > 0)
                    .map(|output| {
                        candidate
                            .context_window
                            .map_or(output, |context| output.min(context))
                    })
            })
    }

    pub fn cache_metrics_available(&self, model_id: &str) -> bool {
        self.adapter.cache_metrics_available(model_id)
    }

    pub(crate) async fn native_auth_headers(&self) -> anyhow::Result<Option<HeaderMap>> {
        if self.adapter.uses_native_auth_headers(&self.definition) {
            Ok(Some(super::baidu::native_auth_headers(self).await?))
        } else {
            Ok(None)
        }
    }
}

pub(super) fn restrict_oauth_origin(url: &Url, expected_base: &str) -> anyhow::Result<()> {
    ensure!(
        url.origin() == Url::parse(expected_base)?.origin()
            && url.username().is_empty()
            && url.password().is_none(),
        "OAuth credentials are restricted to the configured provider's official HTTPS endpoint"
    );
    Ok(())
}

#[derive(Clone, Debug)]
pub struct ProviderRegistry {
    providers: Vec<ProviderRuntime>,
    provider_indices: HashMap<String, usize>,
    routes: BTreeMap<String, ProviderRouteTarget>,
    known_routes: BTreeMap<String, ProviderRouteTarget>,
}

impl ProviderRegistry {
    pub fn new(providers: Vec<ProviderDefinition>) -> anyhow::Result<Self> {
        Self::new_with_env(providers, |name| std::env::var(name).ok())
    }

    pub fn new_with_env(
        providers: Vec<ProviderDefinition>,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Self> {
        ensure!(
            providers
                .iter()
                .filter(|provider| provider.codex_thread_title_model.is_some())
                .count()
                <= 1,
            "only one provider can map Codex thread-title requests"
        );
        ensure!(
            providers
                .iter()
                .filter(|provider| provider.auto_review_model.is_some())
                .count()
                <= 1,
            "only one provider can override Codex review requests"
        );
        let auxiliary_providers = providers
            .iter()
            .filter(|provider| provider.auxiliary_model_upstream)
            .map(|provider| provider.id.as_str())
            .collect::<Vec<_>>();
        ensure!(
            auxiliary_providers.len() <= 1,
            "multiple auxiliary model upstreams configured: {}",
            auxiliary_providers.join(", ")
        );
        let mut provider_ids = HashSet::with_capacity(providers.len());
        let mut runtimes = Vec::with_capacity(providers.len());
        let mut provider_indices = HashMap::with_capacity(providers.len());
        let mut routes = BTreeMap::new();
        let mut known_routes = BTreeMap::new();
        for provider in providers {
            ensure!(
                provider_ids.insert(provider.id.clone()),
                "duplicate provider id: {}",
                provider.id
            );
            let provider_index = runtimes.len();
            provider_indices.insert(provider.id.clone(), provider_index);
            let runtime = ProviderRuntime::new(provider, &env_lookup)?;
            if !runtime.definition.is_remote_mixin() {
                // Only paired gateways publish another instance's auto/ routes.
                ensure!(
                    !runtime
                        .definition
                        .cached_models
                        .iter()
                        .map(|m| &m.id)
                        .chain(&runtime.definition.selected_models)
                        .any(|id| id.starts_with(FUSION_MODEL_PREFIX)),
                    "provider model slug uses a reserved namespace: auto/"
                );
            }
            for (model_index, model) in runtime.definition.cached_models.iter().enumerate() {
                let slug = catalog_model_slug(&model.id, runtime.id());
                validate_catalog_slug(&slug)?;
                let target = ProviderRouteTarget {
                    provider_index,
                    upstream_model_id: model.id.clone(),
                    model_index: Some(model_index),
                };
                insert_route(&runtimes, &runtime, &mut known_routes, &slug, &target)?;
            }
            for upstream_model_id in &runtime.definition.effective_selected_models() {
                let slug = catalog_model_slug(upstream_model_id, runtime.id());
                validate_catalog_slug(&slug)?;
                let model_index = runtime
                    .definition
                    .cached_models
                    .iter()
                    .position(|model| model.id == *upstream_model_id);
                let target = ProviderRouteTarget {
                    provider_index,
                    upstream_model_id: upstream_model_id.clone(),
                    model_index,
                };
                if model_index.is_none() {
                    insert_route(&runtimes, &runtime, &mut known_routes, &slug, &target)?;
                }
                if runtime.definition.enabled && model_index.is_some() {
                    insert_route(&runtimes, &runtime, &mut routes, &slug, &target)?;
                }
            }
            runtimes.push(runtime);
        }
        Ok(Self {
            providers: runtimes,
            provider_indices,
            routes,
            known_routes,
        })
    }

    pub fn providers(&self) -> &[ProviderRuntime] {
        &self.providers
    }

    pub fn provider(&self, provider_id: &str) -> Option<&ProviderRuntime> {
        self.provider_indices
            .get(provider_id)
            .and_then(|index| self.providers.get(*index))
    }

    pub fn auxiliary_image_provider(&self) -> Option<&ProviderRuntime> {
        self.providers.iter().find(|provider| {
            provider.definition().enabled
                && provider.definition().auxiliary_model_upstream
                && provider.image_generation_url().is_some()
        })
    }

    pub fn has_enabled_auxiliary_model_upstream(&self) -> bool {
        self.providers.iter().any(|provider| {
            provider.definition().enabled && provider.definition().auxiliary_model_upstream
        })
    }

    pub fn resolve(&self, catalog_slug: &str) -> Option<ResolvedProviderModel<'_>> {
        self.resolve_from(&self.routes, catalog_slug)
    }

    pub fn resolve_known(&self, catalog_slug: &str) -> Option<ResolvedProviderModel<'_>> {
        self.resolve_from(&self.known_routes, catalog_slug)
    }

    pub fn resolve_auxiliary_model<'a>(
        &'a self,
        upstream_model_id: &str,
    ) -> Option<ResolvedProviderModel<'a>> {
        if is_auto_review_model_id(upstream_model_id) {
            let provider = self.providers.iter().find(|provider| {
                provider.definition.enabled && provider.definition.auto_review_model.is_some()
            })?;
            let configured = configured_auto_review_model(&provider.definition)?;
            let catalog_slug = catalog_model_slug(configured, provider.id());
            return self
                .resolve(&catalog_slug)
                .filter(|resolved| resolved.model.is_some());
        }
        let provider = self.providers.iter().find(|provider| {
            provider.definition.enabled && provider.definition.auxiliary_model_upstream
        })?;
        let model = provider
            .definition
            .cached_models
            .iter()
            .find(|candidate| candidate.id.eq_ignore_ascii_case(upstream_model_id))?;
        let catalog_slug = catalog_model_slug(&model.id, provider.id());
        self.resolve_known(&catalog_slug)
            .filter(|resolved| resolved.model.is_some())
    }

    pub fn resolve_available_model(
        &self,
        upstream_model_id: &str,
    ) -> Option<ResolvedProviderModel<'_>> {
        let mut fallback = None;
        for provider in &self.providers {
            if !provider.definition.enabled {
                continue;
            }
            let catalog_slug = catalog_model_slug(upstream_model_id, provider.id());
            let Some(resolved) = self
                .resolve_known(&catalog_slug)
                .filter(|resolved| resolved.model.is_some())
            else {
                continue;
            };
            if provider
                .definition
                .selected_models
                .iter()
                .any(|selected| selected == upstream_model_id)
            {
                return Some(resolved);
            }
            fallback.get_or_insert(resolved);
        }
        fallback
    }

    /// Resolve a bare upstream model name to the unique configured provider.
    ///
    /// Anthropic-native clients such as Claude Code use model IDs without the
    /// Codex `-provider` suffix. This lookup first accepts the catalog slug and
    /// then falls back to a case-insensitive match across selected models.
    pub fn resolve_native_model(&self, model: &str) -> Option<ResolvedProviderModel<'_>> {
        if let Some(resolved) = self.resolve(model) {
            return Some(resolved);
        }
        // An explicit but hidden/disabled slug must never become an alias for
        // a different provider. Reserved IDs belong to the gateway router.
        if validate_catalog_slug(model).is_err()
            || self
                .known_routes
                .keys()
                .any(|slug| slug.eq_ignore_ascii_case(model))
        {
            return None;
        }
        // The route table already includes the effective selection (including
        // All) and excludes unavailable or disabled entries.
        let mut matches = self
            .routes
            .iter()
            .filter(|(_, target)| target.upstream_model_id.eq_ignore_ascii_case(model));
        let (slug, _) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        self.resolve(slug)
    }

    pub fn routable_models(&self) -> impl Iterator<Item = ResolvedProviderModel<'_>> {
        self.routes
            .keys()
            .filter_map(|slug| self.resolve(slug.as_str()))
    }

    fn resolve_from<'a>(
        &'a self,
        routes: &'a BTreeMap<String, ProviderRouteTarget>,
        catalog_slug: &str,
    ) -> Option<ResolvedProviderModel<'a>> {
        let (catalog_slug, target) = match routes.get_key_value(catalog_slug) {
            Some(route) => route,
            None => {
                let decoded = super::model_alias::unflatten_model_id(catalog_slug)?;
                routes.get_key_value(&decoded)?
            }
        };
        let provider = self.providers.get(target.provider_index)?;
        let model = target
            .model_index
            .and_then(|index| provider.definition.cached_models.get(index));
        Some(ResolvedProviderModel {
            catalog_slug: catalog_slug.as_str(),
            provider,
            upstream_model_id: &target.upstream_model_id,
            model,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ResolvedProviderModel<'a> {
    pub catalog_slug: &'a str,
    pub provider: &'a ProviderRuntime,
    pub upstream_model_id: &'a str,
    pub model: Option<&'a ProviderModel>,
}

fn validate_catalog_slug(slug: &str) -> anyhow::Result<()> {
    ensure!(
        !slug.starts_with(FUSION_MODEL_PREFIX)
            && !slug.starts_with(LEGACY_FUSION_MODEL_PREFIX)
            && !slug.starts_with(OFFICIAL_MODEL_PREFIX)
            && !slug.starts_with(super::model_alias::FLAT_MODEL_PREFIX),
        "provider model slug uses a reserved namespace: {slug}"
    );
    Ok(())
}

pub fn catalog_model_slug(upstream_model_id: &str, provider_id: &str) -> String {
    // A published virtual route must remain a normal provider target here.
    // Keep its upstream id intact so that only its host runs the route.
    if upstream_model_id.starts_with(FUSION_MODEL_PREFIX) {
        return format!("{provider_id}/{upstream_model_id}");
    }
    format!("{upstream_model_id}-{provider_id}")
}

/// Catalog slug Codex must use for guardian auto review.
///
/// Only an explicit review override changes Codex's default model and quota.
pub fn auxiliary_auto_review_slug(providers: &[ProviderDefinition]) -> Option<String> {
    let provider = providers
        .iter()
        .find(|provider| provider.enabled && provider.auto_review_model.is_some())?;
    let model = configured_auto_review_model(provider)?;
    Some(catalog_model_slug(model, &provider.id))
}

fn configured_auto_review_model(provider: &ProviderDefinition) -> Option<&str> {
    provider
        .auto_review_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
}

fn insert_route(
    existing_providers: &[ProviderRuntime],
    current_provider: &ProviderRuntime,
    routes: &mut BTreeMap<String, ProviderRouteTarget>,
    slug: &str,
    target: &ProviderRouteTarget,
) -> anyhow::Result<()> {
    if let Some(existing) = routes.insert(slug.to_owned(), target.clone()) {
        let existing_provider = existing_providers
            .get(existing.provider_index)
            .map(ProviderRuntime::id)
            .unwrap_or("<current>");
        anyhow::bail!(
            "provider model slug collision for {slug}: {}/{} and {}/{}",
            existing_provider,
            existing.upstream_model_id,
            current_provider.id(),
            target.upstream_model_id
        );
    }
    Ok(())
}

pub(super) fn endpoint_url(base_url: &str, path: &str) -> anyhow::Result<Url> {
    let mut base_url = Url::parse(base_url)?;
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
