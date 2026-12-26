//! Catalog service: model enumeration, benchmark targets, and the cached
//! Codex catalog response. Owns the catalog caches that used to live on the
//! server composition; it never depends on the server or CLI layers.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use serde_json::{Value, json};

use crate::anthropic::ModelInfo;
use crate::config::{
    FusionMode, GatewayConfig, aggregate_all_member_options, aggregate_any_member_options,
};
use crate::error::GatewayError;
use crate::provider::capabilities::ProviderCapabilities;
use crate::provider::{
    MetadataResolver, ProviderRegistry, catalog_model_slug, provider_model_display_name,
};
use crate::web_search::WebSearchCapabilities;

use super::{
    apply_auto_review_override, codex_catalog_from_models_with_metadata, load_template_catalog,
};

const CATALOG_SOURCE_CACHE_TTL: Duration = Duration::from_secs(60);
const CATALOG_RESPONSE_CACHE_TTL: Duration = Duration::from_secs(30);
const CONTEXT_WINDOW_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const CONTEXT_WINDOW_CACHE_CAP: usize = 256;

struct CatalogSources {
    template: Option<Value>,
    metadata: MetadataResolver,
}

struct MemberSearchSupport {
    web: Option<bool>,
    client: bool,
}

struct CachedCatalogSources {
    loaded_at: Instant,
    /// Weak so the parsed catalog and template are released as soon as the
    /// request that built them finishes, instead of staying resident until the
    /// next rebuild replaces them.
    sources: Weak<CatalogSources>,
}

struct CachedCatalogResponse {
    generated_at: Instant,
    body: Bytes,
}

type ContextWindowCache = HashMap<(Box<str>, bool), (Instant, u64)>;
type ImageCapabilityCache = HashMap<Box<str>, (Instant, Option<bool>)>;

#[derive(Clone)]
pub(crate) struct CatalogService {
    config: Arc<GatewayConfig>,
    providers: Arc<ProviderRegistry>,
    web_search_capabilities: WebSearchCapabilities,
    sources_cache: Arc<tokio::sync::Mutex<Option<CachedCatalogSources>>>,
    response_cache: Arc<tokio::sync::Mutex<Option<CachedCatalogResponse>>>,
    /// Recently resolved context windows keyed by upstream model id, so a
    /// repeated query does not reload the catalog resolver.
    context_windows: Arc<tokio::sync::Mutex<ContextWindowCache>>,
    image_capabilities: Arc<tokio::sync::Mutex<ImageCapabilityCache>>,
}

impl CatalogService {
    pub(crate) fn load_capabilities(
        config: &mut GatewayConfig,
    ) -> anyhow::Result<WebSearchCapabilities> {
        ProviderCapabilities::from_default_path(&config.providers)?
            .annotate_providers(&mut config.providers);
        WebSearchCapabilities::from_default_path(config)
    }

    // The offline catalog and HTTP gateway must resolve exactly the same
    // provider-qualified IDs, including official references on a cold start.
    pub(crate) fn provider_registry(
        config: &GatewayConfig,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Arc<ProviderRegistry>> {
        let mut runtime_providers = config.providers.clone();
        if let Some(default) = config.default_openai_provider() {
            let default = Self::runtime_default_models(config, default)?;
            // A named Mixin-owned account passively marked as the active Codex
            // primary already lives in `runtime_providers`; update it in place
            // instead of inserting a duplicate provider ID.
            if let Some(existing) = runtime_providers
                .iter_mut()
                .find(|provider| provider.id == default.id)
            {
                for model in default.cached_models {
                    if !existing
                        .cached_models
                        .iter()
                        .any(|cached| cached.id == model.id)
                    {
                        existing.cached_models.push(model);
                    }
                }
            } else {
                runtime_providers.push(default);
            }
        }
        let providers = Arc::new(ProviderRegistry::new_with_env(
            runtime_providers,
            env_lookup,
        )?);
        crate::config::validate_fusion_model_references(
            &config.fusion_profiles,
            &providers,
            config.default_openai_provider(),
        )?;
        crate::config::validate_failover_model_references(
            &config.failover_routes,
            &providers,
            config.default_openai_provider(),
        )?;
        Ok(providers)
    }

    fn runtime_default_models(
        config: &GatewayConfig,
        default: &crate::provider::ProviderDefinition,
    ) -> anyhow::Result<crate::provider::ProviderDefinition> {
        let mut default = default.clone();
        for model in crate::catalog::official_models::selected_official_models(config)? {
            if !default
                .cached_models
                .iter()
                .any(|cached| cached.id == model.id)
            {
                default.cached_models.push(model);
            }
        }
        let legacy_references = config
            .failover_routes
            .iter()
            .flat_map(crate::config::FailoverRoute::models)
            .map(String::as_str)
            .chain(
                config
                    .fusion_profiles
                    .iter()
                    .flat_map(crate::config::FusionProfile::referenced_models),
            )
            .filter_map(|reference| reference.strip_prefix(crate::config::OFFICIAL_MODEL_PREFIX));
        // Explicit legacy selections and route references are addressable
        // during cold start, independently of the published catalogue.
        let legacy_models: Vec<&str> = match default.model_selection {
            crate::provider::ModelSelectionMode::Selected => {
                default.selected_models.iter().map(String::as_str).collect()
            }
            crate::provider::ModelSelectionMode::All => legacy_references.collect(),
        };
        for id in legacy_models {
            if !default.cached_models.iter().any(|model| model.id == id) {
                default.cached_models.push(crate::provider::ProviderModel {
                    id: id.to_owned(),
                    ..Default::default()
                });
            }
        }
        Ok(default)
    }

    pub(crate) async fn context_window(&self, model: &str) -> Result<u64, GatewayError> {
        if let Some(members) = self.config.route_primary_member_models(model) {
            let mut smallest: Option<u64> = None;
            for member in members {
                let window = self.single_model_context_window(&member).await?;
                smallest = Some(smallest.map_or(window, |current| current.min(window)));
            }
            if let Some(window) = smallest {
                return Ok(window);
            }
        }
        self.single_model_context_window(model).await
    }

    async fn single_model_context_window(&self, model: &str) -> Result<u64, GatewayError> {
        let (upstream_model, resolved) = self.resolve_member(model);
        if model.starts_with(crate::config::OFFICIAL_MODEL_PREFIX)
            && let Some(window) = self
                .config
                .default_openai_provider()
                .and_then(|provider| {
                    provider
                        .model_context_overrides
                        .iter()
                        .find(|(id, _)| id.eq_ignore_ascii_case(upstream_model))
                        .map(|(_, window)| *window)
                })
                .filter(|window| *window > 0)
        {
            return Ok(window);
        }
        if let Some(resolved) = resolved {
            if let Some(window) = resolved
                .provider
                .definition()
                .model_context_overrides
                .iter()
                .find(|(id, _)| id.eq_ignore_ascii_case(resolved.upstream_model_id))
                .map(|(_, window)| *window)
                .filter(|window| *window > 0)
            {
                return Ok(window);
            }
            if let Some(window) = resolved
                .model
                .and_then(|model| model.context_window)
                .filter(|window| *window > 0)
            {
                return Ok(window);
            }
        }
        let unresolved = resolved.is_none();
        let cache_key = (Box::from(upstream_model), unresolved);
        {
            let windows = self.context_windows.lock().await;
            if let Some((cached_at, window)) = windows.get(&cache_key)
                && cached_at.elapsed() < CONTEXT_WINDOW_CACHE_TTL
            {
                return Ok(*window);
            }
        }
        let sources = self.catalog_sources().await?;
        let template_window = if unresolved {
            sources.template.as_ref().and_then(|template| {
                super::template::template_model_context_window(Some(template), upstream_model)
            })
        } else {
            None
        };
        let window = match template_window {
            Some(window) => window,
            None => {
                sources
                    .metadata
                    .resolve(upstream_model, self.config.default_context_window)
                    .context_window
            }
        };
        {
            let mut windows = self.context_windows.lock().await;
            if windows.len() >= CONTEXT_WINDOW_CACHE_CAP {
                windows.clear();
            }
            windows.insert(cache_key, (Instant::now(), window));
        }
        Ok(window)
    }

    pub(crate) fn new(
        config: Arc<GatewayConfig>,
        providers: Arc<ProviderRegistry>,
        web_search_capabilities: WebSearchCapabilities,
    ) -> Self {
        Self {
            config,
            providers,
            web_search_capabilities,
            sources_cache: Arc::new(tokio::sync::Mutex::new(None)),
            response_cache: Arc::new(tokio::sync::Mutex::new(None)),
            context_windows: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            image_capabilities: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }

    pub(crate) async fn image_capabilities(&self, members: Vec<&str>) -> HashMap<String, bool> {
        let mut known = HashMap::new();
        let mut unresolved = Vec::new();
        {
            let cached = self.image_capabilities.lock().await;
            for member in members {
                let (upstream, resolved) = self.resolve_member(member);
                if let Some(supports) = resolved
                    .and_then(|resolved| resolved.model)
                    .and_then(|model| model.supports_image)
                {
                    known.insert(member.to_owned(), supports);
                } else if let Some((at, supports)) = cached.get(upstream)
                    && at.elapsed() < CONTEXT_WINDOW_CACHE_TTL
                {
                    if let Some(supports) = supports {
                        known.insert(member.to_owned(), *supports);
                    }
                } else {
                    unresolved.push((member, upstream));
                }
            }
        }
        if !unresolved.is_empty() {
            match self.catalog_sources().await {
                Ok(sources) => {
                    let mut cached = self.image_capabilities.lock().await;
                    for (member, upstream) in unresolved {
                        let supports = self.member_metadata_supports_image(member, &sources);
                        if cached.len() >= CONTEXT_WINDOW_CACHE_CAP {
                            cached.clear();
                        }
                        cached.insert(upstream.into(), (Instant::now(), supports));
                        if let Some(supports) = supports {
                            known.insert(member.to_owned(), supports);
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "failed to load Fusion vision metadata"),
            }
        }
        known
    }

    pub async fn fetch_models(&self) -> Result<Vec<ModelInfo>, GatewayError> {
        let mut models = self.provider_models()?;
        self.web_search_capabilities.annotate_models(&mut models);
        self.append_fusion_models(&mut models);
        if models
            .iter()
            .any(|model| model.owned_by.as_deref() == Some("codex-mixin"))
        {
            let sources = self.catalog_sources().await?;
            self.enrich_route_models(&mut models, &sources);
        }
        Ok(models)
    }

    pub(crate) async fn invalidate_response_cache(&self) {
        *self.response_cache.lock().await = None;
    }

    pub(crate) fn provider_models(&self) -> Result<Vec<ModelInfo>, GatewayError> {
        let mut models = Vec::new();
        for provider in self.providers.providers() {
            let selected = if self
                .config
                .default_openai_provider()
                .is_some_and(|default| {
                    default.id == provider.id() && default.is_default_account_binding()
                }) {
                super::official_models::selected_official_models(&self.config)?
                    .into_iter()
                    .map(|model| model.id)
                    .collect()
            } else {
                provider.definition().effective_selected_models()
            };
            for upstream_model_id in &selected {
                let slug = catalog_model_slug(upstream_model_id, provider.id());
                let Some(resolved) = self.providers.resolve(&slug) else {
                    continue;
                };
                let model = resolved.model.expect("routable model has cached metadata");
                let endpoint = provider.endpoint_for_model(upstream_model_id);
                models.push(ModelInfo {
                    // Public /v1/models IDs stay provider-qualified catalog slugs.
                    // Catalog generation strips the provider suffix via owned_by when it
                    // needs the bare upstream model id for markers/metadata.
                    id: slug,
                    display_name: Some(provider_model_display_name(model, provider.definition())),
                    object: Some("model".to_owned()),
                    created: None,
                    owned_by: Some(provider.id().to_owned()),
                    description: model.description.clone().or_else(|| {
                        Some(format!(
                            "{} model {}",
                            provider.display_name(),
                            upstream_model_id
                        ))
                    }),
                    ratio: model.ratio.clone(),
                    price_type: model.price_type.clone(),
                    context_window: model.context_window,
                    max_output_tokens: model.max_output_tokens,
                    protocol: Some(endpoint.protocol),
                    api_path: Some(endpoint.api_path().to_owned()),
                    supports_image: model.supports_image,
                    supports_thinking: model.supports_thinking,
                    supports_web_search: model.supports_web_search,
                    supports_tool_search: model.supports_tool_search,
                    gateway_client_search_bridge: provider.bridges_client_search(model),
                    supports_function_tools: model.supports_function_tools,
                    capability_probe_error: model.capability_probe_error.clone(),
                    capabilities_probed_at_ms: model.capabilities_probed_at_ms,
                    architecture: None,
                    supported_parameters: Vec::new(),
                    reasoning: None,
                });
            }
        }
        Ok(models)
    }

    pub(crate) async fn antigravity_models(&self) -> Result<Vec<Value>, GatewayError> {
        // Antigravity Desktop allocates up to 32 entries for gateway models.
        const MODEL_LIMIT: usize = 32;
        let mut models = self.provider_models()?;
        if models.len() < MODEL_LIMIT {
            let config = Arc::clone(&self.config);
            let official = tokio::task::spawn_blocking(move || {
                super::official_models::selected_official_models(&config)
            })
            .await
            .map_err(|error| anyhow::anyhow!("official catalog loader failed: {error}"))??;
            models.extend(
                official
                    .into_iter()
                    .filter(|model| {
                        crate::provider::is_official_model_slug(&model.id)
                            && self.providers.resolve_known(&model.id).is_none()
                    })
                    .map(|model| ModelInfo {
                        id: model.id,
                        display_name: model.display_name,
                        context_window: model.context_window,
                        max_output_tokens: model.max_output_tokens,
                        supports_image: model.supports_image,
                        supports_thinking: model.supports_thinking,
                        ..ModelInfo::default()
                    }),
            );
        }
        self.append_fusion_models(&mut models);
        if models
            .iter()
            .any(|model| model.owned_by.as_deref() == Some("codex-mixin"))
        {
            let sources = self.catalog_sources().await?;
            self.enrich_route_models(&mut models, &sources);
        }
        let mut seen = HashSet::new();
        let mut catalog = Vec::new();
        for model in models
            .iter()
            .filter(|model| seen.insert(model.id.as_str()))
            .take(MODEL_LIMIT)
        {
            let context = match model.context_window.filter(|window| *window > 0) {
                Some(window) => window,
                None => self.context_window(&model.id).await?,
            };
            let output = model
                .max_output_tokens
                .filter(|tokens| *tokens > 0)
                .unwrap_or(self.config.default_max_tokens)
                .min(context);
            let thinking = model.supports_thinking == Some(true);
            catalog.push(json!({
                "modelId":model.id,
                "displayName":model.display_name.as_deref().unwrap_or(&model.id),
                "maxTokens":context,
                "maxOutputTokens":output,
                "supportsImages":model.supports_image.unwrap_or(false),
                "supportsThinking":thinking,
            }));
        }
        Ok(catalog)
    }

    fn append_fusion_models(&self, models: &mut Vec<ModelInfo>) {
        models.extend(
            self.config
                .route_models()
                .into_iter()
                .map(|route| ModelInfo {
                    display_name: route.display_name,
                    object: Some("model".to_owned()),
                    owned_by: Some("codex-mixin".to_owned()),
                    description: route.description,
                    context_window: route.context_window,
                    max_output_tokens: route.max_output_tokens,
                    supports_image: route.supports_image,
                    supports_thinking: route.supports_thinking,
                    supports_web_search: route.supports_web_search,
                    id: route.id,
                    ..ModelInfo::default()
                }),
        );
    }

    fn enrich_route_models(&self, models: &mut [ModelInfo], sources: &CatalogSources) {
        let search_by_id: HashMap<_, _> = models
            .iter()
            .filter(|model| model.owned_by.as_deref() != Some("codex-mixin"))
            .map(|model| {
                let support = MemberSearchSupport {
                    web: model.supports_web_search,
                    client: model.supports_tool_search == Some(true)
                        || model.gateway_client_search_bridge,
                };
                (model.id.clone(), support)
            })
            .collect();
        for model in models
            .iter_mut()
            .filter(|model| model.owned_by.as_deref() == Some("codex-mixin"))
        {
            let Some(members) = self.config.route_primary_member_models(&model.id) else {
                continue;
            };
            let fusion = self.config.route_fusion_profile(&model.id);
            let time_rotation =
                fusion.is_some_and(|profile| profile.mode == FusionMode::TimeRotation);
            // Codex chooses deferred tools before the gateway selects a member.
            // Only advertise discovery when every possible single-model turn
            // has native support or an existing bridge in the active catalog.
            model.gateway_client_search_bridge = (fusion.is_none() || time_rotation)
                && !members.is_empty()
                && members.iter().all(|member| {
                    self.resolve_member(member)
                        .1
                        .and_then(|resolved| search_by_id.get(resolved.catalog_slug))
                        .is_some_and(|support| support.client)
                });
            if let Some(window) = members
                .iter()
                .filter_map(|member| self.member_metadata_window(member, sources))
                .min()
            {
                model.context_window = Some(match model.context_window {
                    Some(existing) if existing > 0 => existing.min(window),
                    _ => window,
                });
            }
            if let Some(output) = members
                .iter()
                .filter_map(|member| self.member_metadata_max_output(member, sources))
                .min()
            {
                model.max_output_tokens = Some(match model.max_output_tokens {
                    Some(existing) if existing > 0 => existing.min(output),
                    _ => output,
                });
            }
            if model.supports_image.is_none() {
                model.supports_image = match fusion {
                    Some(profile) if profile.mode == FusionMode::Orchestration => {
                        aggregate_any_member_options(
                            profile
                                .referenced_models()
                                .into_iter()
                                .map(|member| self.member_metadata_supports_image(member, sources)),
                        )
                    }
                    Some(_) => aggregate_all_member_options(
                        members
                            .iter()
                            .map(|member| self.member_metadata_supports_image(member, sources)),
                    ),
                    None => members
                        .first()
                        .and_then(|primary| self.member_metadata_supports_image(primary, sources)),
                };
            }
            if model.supports_thinking.is_none() {
                model.supports_thinking = aggregate_any_member_options(
                    members
                        .iter()
                        .map(|member| self.member_metadata_supports_thinking(member, sources)),
                );
            }
            if model.supports_web_search.is_none() && time_rotation {
                model.supports_web_search = aggregate_all_member_options(
                    members
                        .iter()
                        .map(|member| self.member_supports_web_search(member, &search_by_id)),
                );
            }
        }
    }

    fn resolve_member<'a>(
        &'a self,
        member: &'a str,
    ) -> (&'a str, Option<crate::provider::ResolvedProviderModel<'a>>) {
        if let Some(official_model) = member.strip_prefix(crate::config::OFFICIAL_MODEL_PREFIX) {
            if let Some(default_provider) = self.config.default_openai_provider() {
                let exact_id = self
                    .providers
                    .provider(&default_provider.id)
                    .and_then(|runtime| {
                        runtime
                            .definition()
                            .cached_models
                            .iter()
                            .find(|model| model.id.eq_ignore_ascii_case(official_model))
                            .map(|model| model.id.as_str())
                    })
                    .unwrap_or(official_model);
                let slug = crate::provider::catalog_model_slug(exact_id, &default_provider.id);
                if let Some(resolved) = self.providers.resolve_known(&slug) {
                    return (resolved.upstream_model_id, Some(resolved));
                }
            }
            return (official_model, None);
        }
        match self.providers.resolve_known(member) {
            Some(resolved) => (resolved.upstream_model_id, Some(resolved)),
            None => (member, None),
        }
    }

    fn member_metadata_window(&self, member: &str, sources: &CatalogSources) -> Option<u64> {
        let (upstream, resolved) = self.resolve_member(member);
        if member.starts_with(crate::config::OFFICIAL_MODEL_PREFIX)
            && let Some(window) = self
                .config
                .default_openai_provider()
                .and_then(|provider| {
                    provider
                        .model_context_overrides
                        .iter()
                        .find(|(id, _)| id.eq_ignore_ascii_case(upstream))
                        .map(|(_, window)| *window)
                })
                .filter(|window| *window > 0)
        {
            return Some(window);
        }
        if let Some(resolved) = resolved {
            if let Some(window) = resolved
                .provider
                .definition()
                .model_context_overrides
                .iter()
                .find(|(id, _)| id.eq_ignore_ascii_case(resolved.upstream_model_id))
                .map(|(_, window)| *window)
                .filter(|window| *window > 0)
            {
                return Some(window);
            }
            if let Some(window) = resolved
                .model
                .and_then(|model| model.context_window)
                .filter(|window| *window > 0)
            {
                return Some(window);
            }
        } else if let Some(window) =
            super::template::template_model_context_window(sources.template.as_ref(), upstream)
        {
            return Some(window);
        }
        let resolved = sources
            .metadata
            .resolve(upstream, self.config.default_context_window);
        (resolved.context_window > 0).then_some(resolved.context_window)
    }

    fn member_metadata_max_output(&self, member: &str, sources: &CatalogSources) -> Option<u64> {
        let (upstream, resolved) = self.resolve_member(member);
        if let Some(output) = resolved
            .and_then(|resolved| resolved.model)
            .and_then(|model| model.max_output_tokens)
            .filter(|tokens| *tokens > 0)
        {
            return Some(output);
        }
        sources
            .metadata
            .resolve(upstream, self.config.default_context_window)
            .max_output_tokens
            .filter(|tokens| *tokens > 0)
    }

    fn member_metadata_supports_image(
        &self,
        member: &str,
        sources: &CatalogSources,
    ) -> Option<bool> {
        let (upstream, resolved) = self.resolve_member(member);
        if let Some(supports) = resolved
            .and_then(|resolved| resolved.model)
            .and_then(|model| model.supports_image)
        {
            return Some(supports);
        }
        let metadata = sources
            .metadata
            .resolve(upstream, self.config.default_context_window);
        metadata.supports_image.or_else(|| {
            (!metadata.input_modalities.is_empty())
                .then(|| metadata.input_modalities.iter().any(|item| item == "image"))
        })
    }

    fn member_metadata_supports_thinking(
        &self,
        member: &str,
        sources: &CatalogSources,
    ) -> Option<bool> {
        let (upstream, resolved) = self.resolve_member(member);
        if let Some(supports) = resolved
            .and_then(|resolved| resolved.model)
            .and_then(|model| model.supports_thinking)
        {
            return Some(supports);
        }
        sources
            .metadata
            .resolve(upstream, self.config.default_context_window)
            .supports_thinking
    }

    fn member_supports_web_search(
        &self,
        member: &str,
        search_by_id: &HashMap<String, MemberSearchSupport>,
    ) -> Option<bool> {
        let (_, resolved) = self.resolve_member(member);
        if let Some(resolved) = resolved {
            if let Some(flag) = search_by_id
                .get(resolved.catalog_slug)
                .and_then(|support| support.web)
            {
                return Some(flag);
            }
            if let Some(flag) = resolved.model.and_then(|model| model.supports_web_search) {
                return Some(flag);
            }
        }
        search_by_id.get(member).and_then(|support| support.web)
    }

    async fn catalog_sources(&self) -> Result<Arc<CatalogSources>, GatewayError> {
        let mut cache = self.sources_cache.lock().await;
        if let Some(cached) = cache
            .as_ref()
            .filter(|cached| cached.loaded_at.elapsed() < CATALOG_SOURCE_CACHE_TTL)
            && let Some(sources) = cached.sources.upgrade()
        {
            return Ok(sources);
        }
        let sources = tokio::task::spawn_blocking(|| -> anyhow::Result<CatalogSources> {
            Ok(CatalogSources {
                template: load_template_catalog(None)?,
                metadata: MetadataResolver::from_default_files()?,
            })
        })
        .await
        .map_err(|error| anyhow::anyhow!("catalog source loader failed: {error}"))??;
        let sources = Arc::new(sources);
        *cache = Some(CachedCatalogSources {
            loaded_at: Instant::now(),
            sources: Arc::downgrade(&sources),
        });
        Ok(sources)
    }

    pub(crate) async fn catalog_response(&self) -> Result<Bytes, GatewayError> {
        let mut cache = self.response_cache.lock().await;
        if let Some(cached) = cache.as_ref() {
            if cached.generated_at.elapsed() < CATALOG_RESPONSE_CACHE_TTL {
                return Ok(cached.body.clone());
            }
            // Drop an expired body instead of holding its bytes until the next
            // regeneration overwrites it.
            *cache = None;
        }

        let models = self.fetch_models().await?;
        let sources = self.catalog_sources().await?;
        let default_context_window = self.config.default_context_window;
        let auto_review_slug = crate::provider::auxiliary_auto_review_slug(&self.config.providers);
        let body = tokio::task::spawn_blocking(move || {
            let mut catalog = codex_catalog_from_models_with_metadata(
                &models,
                default_context_window,
                sources.template.as_ref(),
                &sources.metadata,
            );
            apply_auto_review_override(&mut catalog, auto_review_slug.as_deref())?;
            Ok::<Bytes, anyhow::Error>(Bytes::from(serde_json::to_vec(&catalog)?))
        })
        .await
        .map_err(|error| anyhow::anyhow!("catalog response generator failed: {error}"))??;
        *cache = Some(CachedCatalogResponse {
            generated_at: Instant::now(),
            body: body.clone(),
        });
        // Release the cached body once it expires even if no further request
        // arrives to notice it; the mutex keeps the cleanup task cheap.
        let response_cache = Arc::clone(&self.response_cache);
        tokio::spawn(async move {
            tokio::time::sleep(CATALOG_RESPONSE_CACHE_TTL).await;
            let mut cache = response_cache.lock().await;
            if cache
                .as_ref()
                .is_some_and(|cached| cached.generated_at.elapsed() >= CATALOG_RESPONSE_CACHE_TTL)
            {
                *cache = None;
            }
        });
        Ok(body)
    }
}
