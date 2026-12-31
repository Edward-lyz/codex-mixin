use super::*;
use crate::platform::proxy::ProxySelection;
use std::sync::Arc;

use crate::catalog::CatalogService;
use crate::gateway::GatewayExecutor;
use crate::upstream::UpstreamAccess;

pub use crate::upstream::AnthropicByteStream;

/// Composition of the components a server handler needs. It owns no upstream
/// send logic, no auth runtime, and no routing; those live in `upstream` and
/// `gateway`.
#[derive(Clone)]
pub struct AppState {
    pub(super) activity: Arc<super::activity::RequestActivity>,
    pub(super) plugin_mcp_permits: Arc<tokio::sync::Semaphore>,
    pub(super) plugin_mcp_sessions: Arc<super::plugin_mcp::Sessions>,
    pub(crate) config: Arc<GatewayConfig>,
    pub(crate) providers: Arc<ProviderRegistry>,
    /// Shared upstream transport and auth runtimes (official + DUCX).
    pub(crate) upstream: Arc<UpstreamAccess>,
    /// Gateway execution: routing, request plans, single-request streaming.
    pub(crate) gateway: Arc<GatewayExecutor>,
    /// Shared adaptive Fusion session stickiness, cooldowns, and routing metrics.
    pub(crate) fusion: Arc<crate::fusion::FusionRuntime>,
    websocket_proxy_env: ProxySelection,
    pub(super) image_routes: ImageRouteRegistry,
    pub(super) realtime_calls:
        Arc<tokio::sync::Mutex<std::collections::VecDeque<super::realtime::NativeRealtimeCall>>>,
    pub(super) benchmarks: ModelBenchmarkManager,
    /// Per-session provider prompt-prefix shapes, used to report where the
    /// upstream prefix cache was lost.
    pub(crate) cache_shapes: Arc<CacheShapeTracker>,
    pub(super) web_search_capabilities: WebSearchCapabilities,
    /// Catalog generation, sources, and cached catalog responses.
    pub(crate) catalog: Arc<CatalogService>,
}

// Only handlers on the paired surface use this extractor. Install a typed
// grant on a request-local executor so fallbacks and Fusion inherit it, with
// no client-supplied policy headers or changes to another request's state.
impl axum::extract::FromRequestParts<AppState> for AppState {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let mut current = state.clone();
        // Preserve accounting identity even for unrestricted paired devices.
        // A server-created extension cannot be forged by a local HTTP caller.
        if let Some(owner) = parts.extensions.remove::<super::remote::GrantOwner>() {
            let tracker = Arc::make_mut(&mut current.cache_shapes);
            tracker.grant_id = Some(owner.id);
            tracker.grant_agent = owner.usage_agent;
            Arc::make_mut(&mut current.gateway).cache_shapes = Arc::clone(&current.cache_shapes);
        }
        if let Some(access) = parts
            .extensions
            .get::<Arc<crate::config::devices::Access>>()
        {
            let gateway = Arc::make_mut(&mut current.gateway);
            gateway.access = Some(Arc::clone(access));
        }
        Ok(current)
    }
}

impl AppState {
    pub(super) fn bind_grant_catalog(
        &mut self,
        catalog: Option<crate::context::client_tools::GrantCatalog>,
    ) {
        if catalog.is_some() {
            Arc::make_mut(&mut self.gateway).grant_catalog = catalog;
        }
    }

    /// Explicit formal-gateway startup hook: staging and one-shot CLI states
    /// never enable activation-scoped plugin reporting.
    pub(super) fn enable_plugin_reporting(&self) {
        if let Err(error) = self.gateway.plugins.enable_report_activations() {
            tracing::warn!(%error, "native plugin report activation unavailable");
        }
    }

    pub(super) async fn disable_plugin_reporting(&self) {
        self.gateway.plugins.disable_report_activations().await;
    }

    /// Adapters request upstream SSE even for callers collecting a single JSON
    /// reply. Scope that choice to this request, including retries and Fusion.
    pub(super) fn with_downstream(mut self, protocol: ClientProtocol, streaming: bool) -> Self {
        if self.gateway.plugins.exposes_client_context() {
            let gateway = Arc::make_mut(&mut self.gateway);
            gateway.client_protocol = protocol;
            gateway.client_streaming = streaming;
        }
        if !streaming {
            Arc::make_mut(&mut self.upstream).use_total_response_deadline();
            Arc::make_mut(&mut self.gateway).upstream = Arc::clone(&self.upstream);
        }
        self
    }

    pub fn new(config: GatewayConfig) -> anyhow::Result<Self> {
        Self::with_env_lookup(config, |name| std::env::var(name).ok())
    }

    pub fn with_env_lookup(
        config: GatewayConfig,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Self> {
        Self::from_config(config, env_lookup, None)
    }

    pub(super) fn reconfigured(&self, config: GatewayConfig) -> anyhow::Result<Self> {
        Self::from_config(config, |name| std::env::var(name).ok(), Some(self))
    }

    fn from_config(
        mut config: GatewayConfig,
        env_lookup: impl Fn(&str) -> Option<String>,
        previous: Option<&Self>,
    ) -> anyhow::Result<Self> {
        let web_search_capabilities = CatalogService::load_capabilities(&mut config)?;
        Self::build(config, web_search_capabilities, env_lookup, previous)
    }

    pub fn with_web_search_capabilities(
        config: GatewayConfig,
        web_search_capabilities: WebSearchCapabilities,
    ) -> anyhow::Result<Self> {
        Self::build(
            config,
            web_search_capabilities,
            |name| std::env::var(name).ok(),
            None,
        )
    }

    fn build(
        config: GatewayConfig,
        web_search_capabilities: WebSearchCapabilities,
        env_lookup: impl Fn(&str) -> Option<String>,
        previous: Option<&Self>,
    ) -> anyhow::Result<Self> {
        crate::config::validate_cors_origins(&config.cors_allowed_origins)?;
        validate_fusion_profiles(&config.fusion_profiles)?;
        crate::config::validate_failover_routes(&config.failover_routes)?;
        let websocket_proxy_env = ProxySelection::from_lookup(&env_lookup);
        // An archived session stays readable after the feature is switched off,
        // so the engine also opens when the database already exists.
        let context_database = crate::context::database_path_with(&env_lookup)?;
        let plugin_root = env_lookup("CODEX_GATEWAY_CONFIG")
            .filter(|path| !path.is_empty())
            .and_then(|path| {
                std::path::absolute(&path)
                    .ok()
                    .and_then(|abs| abs.parent().map(|parent| parent.join("native-plugins")))
            });
        let context_database =
            (config.context.enabled || context_database.exists()).then_some(context_database);
        let providers = CatalogService::provider_registry(&config, env_lookup)?;
        let config = Arc::new(config);
        let plugins = Arc::new(match plugin_root {
            Some(root) => crate::plugin_pipeline::PluginPipeline::load_from_root(root)?,
            None => crate::plugin_pipeline::PluginPipeline::load_default()?,
        });
        let mut upstream = UpstreamAccess::new(
            Arc::clone(&config),
            websocket_proxy_env.clone(),
            Arc::clone(&plugins),
        )?;
        if let Some(old) = previous {
            upstream.inherit_sessions(&old.upstream);
        }
        let upstream = Arc::new(upstream);
        let mut repair_owners = std::collections::HashSet::new();
        let unchanged: std::collections::HashSet<_> = providers
            .providers()
            .iter()
            .filter(|p| {
                let def = p.definition();
                // A file-backed login or sidecar can change accounts without
                // changing its configured ID. Never infer continuity there.
                def.enabled
                    && !def.auth.api_key.trim().is_empty()
                    && def.oauth.is_none()
                    && def.discovered_credential.is_none()
                    && def.native_plugin_id.is_none()
                    && !p.uses_managed_auth_bridge()
                    && def.request_policy.custom_headers_from_env.is_empty()
            })
            .filter_map(|p| {
                let prior = previous?.providers.provider(p.id())?.definition();
                let current = p.definition();
                if prior.same_serving_definition(current) {
                    repair_owners.insert(p.id().to_owned());
                    return Some(p.id().to_owned());
                }
                // A directory refresh can add unrelated models between tool
                // calls. Only the original author may continue an existing
                // repair after its exact route and model are checked below.
                let mut before = prior.clone();
                let mut after = current.clone();
                for def in [&mut before, &mut after] {
                    def.clear_non_serving_metadata();
                    def.cached_models.clear();
                    def.new_models.clear();
                }
                if before == after {
                    repair_owners.insert(p.id().to_owned());
                }
                None
            })
            .collect();
        let image_routes = previous
            .map(|old| old.image_routes.for_unchanged_providers(&unchanged))
            .unwrap_or_default();
        // The primary can be removed from config.providers while still
        // serving native requests. Use the complete runtime provider set.
        let owners = providers
            .providers()
            .iter()
            .map(crate::provider::ProviderRuntime::definition)
            .collect::<Vec<_>>();
        let cache_shapes = match previous {
            Some(old) => Arc::new(old.cache_shapes.for_providers(&owners)?),
            None => Arc::new(CacheShapeTracker::with_usage(
                crate::gateway::TokenUsageAggregator::try_from_default_path()?
                    .with_providers(&owners)?,
            )),
        };
        cache_shapes.usage().bind_usage_plugins(&plugins);
        let context = match context_database {
            Some(path) => match previous
                .and_then(|old| old.gateway.context_engine())
                .filter(|engine| engine.settings() == &config.context)
            {
                Some(engine) => Some(engine),
                None => Some(Arc::new(crate::context::ContextEngine::open(
                    config.context.clone(),
                    &path,
                )?)),
            },
            None => None,
        };
        let gateway = Arc::new(GatewayExecutor::new(
            Arc::clone(&config),
            Arc::clone(&providers),
            Arc::clone(&upstream),
            Arc::clone(&cache_shapes),
            web_search_capabilities.clone(),
            image_routes.clone(),
            context,
            plugins,
            previous.map(|old| (old.gateway.as_ref(), &unchanged)),
        ));
        // Fusion also remembers the model that owns a response/tool call.
        // A matching profile name alone cannot carry that ownership forward.
        let fusion = previous
            .map(|old| {
                let same_clients = old.config.gateway_api_key == config.gateway_api_key
                    && old.config.gateway_api_keys == config.gateway_api_keys
                    && old.config.gateway_client_keys == config.gateway_client_keys
                    && old.config.accept_codex_oauth == config.accept_codex_oauth
                    && old.config.codex_auth_path == config.codex_auth_path;
                let same_profiles = same_clients
                    && old.config.fusion_profiles == config.fusion_profiles
                    && old.config.failover_routes == config.failover_routes;
                if same_profiles
                    && config
                        .fusion_profiles
                        .iter()
                        .flat_map(crate::config::FusionProfile::referenced_models)
                        .all(|model| {
                            old.gateway
                                .keeps_model_binding(&providers, model, &unchanged)
                        })
                {
                    return old.fusion.clone();
                }
                let stable = config
                    .fusion_profiles
                    .iter()
                    .filter(|p| old.config.fusion_profiles.contains(p))
                    .map(|p| p.id.as_str())
                    .collect();
                // Only the final author's own repair can survive. Never infer
                // continuity from the name of a route that can fail over to
                // another account. The critic panel has already finished.
                let keep_repairs = same_profiles
                    && config.fusion_profiles.iter().all(|profile| {
                        !config
                            .failover_routes
                            .iter()
                            .any(|route| route.entry_model() == profile.final_model)
                            && old.gateway.keeps_model_binding(
                                &providers,
                                &profile.final_model,
                                &repair_owners,
                            )
                    });
                Arc::new(old.fusion.after_binding_reset(&stable, keep_repairs))
            })
            .unwrap_or_default();
        let catalog = Arc::clone(&gateway.catalog);
        Ok(Self {
            activity: previous.map(|old| old.activity.clone()).unwrap_or_default(),
            plugin_mcp_permits: previous
                .map(|old| Arc::clone(&old.plugin_mcp_permits))
                .unwrap_or_else(|| {
                    Arc::new(tokio::sync::Semaphore::new(
                        super::plugin_mcp::MAX_IN_FLIGHT,
                    ))
                }),
            plugin_mcp_sessions: previous
                .map(|old| Arc::clone(&old.plugin_mcp_sessions))
                .unwrap_or_default(),
            config,
            providers,
            upstream,
            gateway,
            fusion,
            websocket_proxy_env,
            image_routes,
            realtime_calls: previous
                .map(|old| old.realtime_calls.clone())
                .unwrap_or_default(),
            benchmarks: previous
                .map(|old| old.benchmarks.clone())
                .unwrap_or_else(ModelBenchmarkManager::from_default_path),
            cache_shapes,
            web_search_capabilities,
            catalog,
        })
    }

    pub(super) fn websocket_proxy_env(&self) -> &ProxySelection {
        &self.websocket_proxy_env
    }

    pub fn refresh_web_search_catalog(
        &self,
        models: &[crate::anthropic::ModelInfo],
    ) -> anyhow::Result<()> {
        self.web_search_capabilities
            .refresh_catalog(models, &self.providers)
    }

    pub async fn probe_web_search_capabilities(
        &self,
        models: &mut [crate::anthropic::ModelInfo],
        force: bool,
    ) -> anyhow::Result<WebSearchProbeSummary> {
        self.web_search_capabilities
            .probe_models(models, &self.config, &self.providers, force)
            .await
    }

    pub async fn fetch_models(&self) -> Result<Vec<crate::anthropic::ModelInfo>, GatewayError> {
        self.catalog.fetch_models().await
    }

    /// Model discovery for CLI and HTTP consumers, including pricing and
    /// origin. Inference paths use the lighter internal catalog.
    pub async fn model_directory(
        &self,
    ) -> Result<Vec<crate::provider::DirectoryModel>, GatewayError> {
        self.catalog
            .directory(Arc::clone(&self.cache_shapes.usage().prices))
            .await
    }

    pub async fn fetch_official_models_catalog(&self, source_url: &str) -> anyhow::Result<Value> {
        crate::catalog::official::fetch_cached_catalog(source_url).await
    }
}
