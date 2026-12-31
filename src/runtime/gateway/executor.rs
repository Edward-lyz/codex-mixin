use std::convert::Infallible;
use std::sync::Arc;

use axum::http::HeaderMap;
use bytes::Bytes;
use futures_util::StreamExt;

use super::cache_usage::usage_client;
use super::context_loop::ContextRun;
use super::provider::stream_provider_attempt;
use super::router::stable_session_routing;
use super::{RequestPlan, UpstreamTarget};
use crate::config::GatewayConfig;
use crate::context::ContextEngine;
use crate::error::GatewayError;
use crate::gateway::{
    CacheShape, CacheShapeTracker, PrefixObservation, ProviderResponseRequest,
    record_provider_prefix,
};
use crate::images::{
    ImageRouteRegistry, normalize_provider_images_blocking, normalize_provider_images_for_fallback,
};
use crate::plugin_pipeline::AttemptDecision;
use crate::protocol::ResponseStream;
use crate::protocol::openai_events::UpstreamAttemptMetadata;
use crate::protocol::sse::{
    SseDecoder, encode_event, encode_raw_event, event_contains_response_metadata,
};
use crate::provider::{ProviderRegistry, ProviderRuntime};
use crate::upstream::UpstreamAccess;
use crate::web_search::WebSearchCapabilities;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoutePurpose {
    General,
    Messages,
    MessagesCount,
}

struct ProviderStreamPlan<'a> {
    downstream_model: Option<&'a str>,
    catalog_slug: &'a str,
    provider_id: &'a str,
    upstream_model_id: &'a str,
    routing: Option<&'a super::UpstreamRouting>,
    native_messages: Option<&'a (crate::anthropic::MessageRequest, serde_json::Value)>,
}

/// Gateway execution component: routing, single-request execution, and cache
/// observation. Owns the components a request needs and never depends on the
/// server or CLI layers.
#[derive(Clone)]
pub(crate) struct GatewayExecutor {
    /// Set only on a request-local clone after the host authenticates a grant.
    pub(crate) access: Option<Arc<crate::config::devices::Access>>,
    /// Computed solely from this turn's live input before joining grant history.
    pub(crate) grant_catalog: Option<crate::context::client_tools::GrantCatalog>,
    // Set on the request-local clone only. Never add private fields to a tool result.
    pub(crate) gemini_ingress: bool,
    pub(crate) client_protocol: super::ClientProtocol,
    pub(crate) client_streaming: bool,
    pub(crate) config: Arc<GatewayConfig>,
    pub(crate) providers: Arc<ProviderRegistry>,
    pub(crate) upstream: Arc<UpstreamAccess>,
    pub(crate) cache_shapes: Arc<CacheShapeTracker>,
    pub(crate) warmup: Arc<super::warmup::WarmupManager>,
    recent_fallbacks: Arc<super::failover::RecentFallbacks>,
    pub(crate) output_limits: Arc<super::output_limit::OutputLimitMemory>,
    web_search_capabilities: WebSearchCapabilities,
    image_routes: ImageRouteRegistry,
    context: Option<Arc<ContextEngine>>,
    pub(crate) catalog: Arc<crate::catalog::CatalogService>,
    pub(crate) plugins: Arc<crate::plugin_pipeline::PluginPipeline>,
}

/// A completed official upstream send with its prefix observation, ready for
/// the server layer to wrap into an HTTP response.
pub(crate) struct OfficialSendResult {
    pub(crate) response: reqwest::Response,
    pub(crate) observation: Option<PrefixObservation>,
    pub(crate) plaintext_collaboration: bool,
}

impl GatewayExecutor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        config: Arc<GatewayConfig>,
        providers: Arc<ProviderRegistry>,
        upstream: Arc<UpstreamAccess>,
        cache_shapes: Arc<CacheShapeTracker>,
        web_search_capabilities: WebSearchCapabilities,
        image_routes: ImageRouteRegistry,
        context: Option<Arc<ContextEngine>>,
        plugins: Arc<crate::plugin_pipeline::PluginPipeline>,
        previous: Option<(&Self, &std::collections::HashSet<String>)>,
    ) -> Self {
        let mut warmup = super::warmup::WarmupManager::new(
            Arc::clone(&config),
            Arc::clone(&providers),
            Arc::clone(&upstream),
            Arc::clone(&cache_shapes),
        );
        if let Some((old, owners)) = previous {
            warmup.inherit_compatible_targets(&old.warmup, owners);
        }
        let catalog = Arc::new(crate::catalog::CatalogService::new(
            Arc::clone(&config),
            Arc::clone(&providers),
            web_search_capabilities.clone(),
        ));
        let preserve_routes = previous.is_some_and(|(old, owners)| {
            old.config.failover_routes == config.failover_routes
                && config
                    .failover_routes
                    .iter()
                    .flat_map(crate::config::FailoverRoute::models)
                    .all(|model| old.keeps_model_binding(&providers, model, owners))
        });
        Self {
            access: None,
            grant_catalog: None,
            gemini_ingress: false,
            client_protocol: super::ClientProtocol::Responses,
            client_streaming: true,
            config,
            providers,
            upstream,
            cache_shapes,
            warmup: Arc::new(warmup),
            output_limits: previous
                .map(|(old, owners)| Arc::new(old.output_limits.for_unchanged_providers(owners)))
                .unwrap_or_default(),
            recent_fallbacks: previous
                .filter(|_| preserve_routes)
                .map(|(old, _)| old.recent_fallbacks.clone())
                .unwrap_or_default(),
            web_search_capabilities,
            image_routes,
            context,
            catalog,
            plugins,
        }
    }

    /// A remembered route points at the published model, not just the spelling
    /// of an alias. Never carry its state to another provider or account.
    pub(crate) fn keeps_model_binding(
        &self,
        next: &ProviderRegistry,
        model: &str,
        unchanged: &std::collections::HashSet<String>,
    ) -> bool {
        next.resolve_known(model)
            .zip(self.providers.resolve_known(model))
            .is_some_and(|(new, old)| {
                new.provider.id() == old.provider.id()
                    && new.upstream_model_id == old.upstream_model_id
                    && new.model == old.model
                    && unchanged.contains(new.provider.id())
            })
    }

    pub(crate) fn context_engine(&self) -> Option<Arc<ContextEngine>> {
        self.context.clone()
    }

    pub(crate) fn context_enabled(&self) -> bool {
        self.context
            .as_ref()
            .is_some_and(|engine| engine.is_enabled())
    }

    /// True when the request must go through a `RequestPlan` instead of the
    /// official passthrough: context management, failover or an active request policy.
    pub(crate) fn plan_required(
        &self,
        body: &serde_json::Value,
        route: &super::ResolvedModelRoute,
    ) -> bool {
        self.access.is_some()
            || self.context_required(body)
            || route.native_responses().is_some_and(|(endpoint, model)| {
                self.plugins.has_gateway_hooks()
                    || self
                        .plugins
                        .requires_official_plan(&endpoint.provider_id, model)
                    || (body["stream"] == true && self.plugins.observes_official())
            })
            || matches!(route, super::ResolvedModelRoute::Provider { provider_id, upstream_model_id, failover_entry, .. }
                if super::failover::route_for(
                    &self.config.failover_routes,
                    self,
                    provider_id,
                    upstream_model_id,
                    failover_entry.as_deref(),
                    body["model"].as_str(),
                ).is_some())
    }

    pub(crate) fn context_required(&self, body: &serde_json::Value) -> bool {
        self.context_enabled()
            || self.context.is_some()
                && body
                    .get("input")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|items| {
                        items
                            .iter()
                            .any(crate::context::checkpoint::is_checkpoint_item)
                    })
    }

    /// Authenticated client display name, or a stable placeholder when the
    /// build has no client keys. Context sessions never merge clients.
    pub(crate) fn client_identity(&self, headers: &HeaderMap) -> String {
        // The first segment of an archive key is the checkpoint owner.
        // Thread affinity alone cannot distinguish two legitimate forks.
        if let Some(device) = headers
            .get(crate::gateway_access::DEVICE_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| uuid::Uuid::parse_str(v).ok())
        {
            return format!("device/{device}");
        }
        self.config
            .gateway_client_keys
            .authenticate(headers)
            .map(|client| client.display_name().to_owned())
            .unwrap_or_else(|| "gateway".to_owned())
    }

    pub(crate) fn usage_agent(&self, headers: &HeaderMap) -> String {
        let keys = &self.config.gateway_client_keys;
        if !self.plugins.has_usage_agents() {
            return usage_client(headers, keys);
        }
        let authenticated = keys.authenticate(headers);
        if let Some(crate::gateway_access::GatewayClient::Framework(id)) = &authenticated
            && let Some(agent) = self.plugins.usage_agent(Some(id), None)
        {
            return agent;
        }
        let identified = usage_client(headers, keys);
        if identified == "gateway" && authenticated.is_none() {
            let ua = headers
                .get(axum::http::header::USER_AGENT)
                .and_then(|header| header.to_str().ok());
            return self.plugins.usage_agent(None, ua).unwrap_or(identified);
        }
        identified
    }

    pub(crate) async fn resolve_model_route(
        &self,
        model: &str,
    ) -> Result<super::ResolvedModelRoute, GatewayError> {
        self.resolve_route(model, RoutePurpose::General).await
    }

    pub(crate) async fn resolve_messages_route(
        &self,
        model: &str,
    ) -> Result<super::ResolvedModelRoute, GatewayError> {
        self.resolve_route(model, RoutePurpose::Messages).await
    }

    pub(crate) async fn resolve_count_route(
        &self,
        model: &str,
    ) -> Result<super::ResolvedModelRoute, GatewayError> {
        self.resolve_route(model, RoutePurpose::MessagesCount).await
    }

    async fn resolve_route(
        &self,
        model: &str,
        purpose: RoutePurpose,
    ) -> Result<super::ResolvedModelRoute, GatewayError> {
        let accept_native_id = purpose != RoutePurpose::General;
        if let Some(route) = super::failover::route_by_entry(&self.config.failover_routes, model) {
            let target = self
                .resolve_model_reference(&route.source)
                .or_else(|error| {
                    route
                        .fallbacks
                        .iter()
                        .find_map(|model| self.resolve_model_reference(model).ok())
                        .ok_or(error)
                })?;
            return Ok(target.with_failover_entry(route.entry_model()));
        }
        if let Some(upstream_model) = model.strip_prefix(crate::config::OFFICIAL_MODEL_PREFIX) {
            return self.default_model_route(model, upstream_model);
        }
        let router = super::ModelRouter::new(
            &self.config.fusion_profiles,
            &self.config.failover_routes,
            &self.providers,
        );
        let custom_result = router.resolve(model);
        if let Ok(route) = custom_result {
            return self.bind_model_route(route);
        }
        // A configured but delisted review target must not silently send a
        // Messages prompt to a different account or provider.
        if self.providers.resolve_known(model).is_some()
            || (accept_native_id && router.has_review_mapping(model))
        {
            return custom_result;
        }
        let auto_review = model.eq_ignore_ascii_case(super::AUTO_REVIEW_MODEL_SLUG);
        let default_model = self
            .config
            .default_openai_provider()
            .and_then(|default| self.providers.provider(&default.id))
            .and_then(|provider| {
                provider
                    .definition()
                    .cached_models
                    .iter()
                    .find(|candidate| candidate.id.eq_ignore_ascii_case(model))
            });
        if let Some(default_model) = default_model {
            return self.default_model_route(model, &default_model.id);
        }
        if auto_review
            && let Ok(route) = self.default_model_route(model, super::AUTO_REVIEW_MODEL_SLUG)
            && let Some((endpoint, _)) = route.native_responses()
            // Local token estimates only need the binding. Looking up
            // outbound credentials here may trigger an OAuth refresh.
            && (purpose == RoutePurpose::MessagesCount
                || self.upstream.bound_responses_auth(endpoint, false).await.is_ok())
        {
            return Ok(route);
        }
        if auto_review
            && !accept_native_id
            && let Some(resolved) = self
                .providers
                .resolve_available_model(super::AUTO_REVIEW_MODEL_SLUG)
        {
            return Ok(super::ResolvedModelRoute::Provider {
                catalog_slug: resolved.catalog_slug.to_owned(),
                provider_id: resolved.provider.id().to_owned(),
                upstream_model_id: resolved.upstream_model_id.to_owned(),
                native_responses: None,
                failover_entry: None,
            });
        }
        // An implicit Messages review target must also be a unique selected
        // model. The generic review fallback can prefer a cached, unselected
        // provider over one with all models enabled. Keep GPT names reserved.
        if accept_native_id
            && (auto_review || !crate::provider::is_official_model_slug(model))
            && let Some(resolved) = self.providers.resolve_native_model(model)
        {
            return self.resolve_model_reference(resolved.catalog_slug);
        }
        custom_result
    }

    fn bind_model_route(
        &self,
        mut route: super::ResolvedModelRoute,
    ) -> Result<super::ResolvedModelRoute, GatewayError> {
        if let super::ResolvedModelRoute::Provider {
            provider_id,
            native_responses,
            ..
        } = &mut route
            && self
                .config
                .default_openai_provider()
                .is_some_and(|provider| provider.id == *provider_id)
        {
            *native_responses = Some(Box::new(self.default_responses_endpoint()?));
        }
        Ok(route)
    }

    fn default_model_route(
        &self,
        catalog_slug: &str,
        upstream_model_id: &str,
    ) -> Result<super::ResolvedModelRoute, GatewayError> {
        let endpoint = self.default_responses_endpoint()?;
        if let Some(provider) = self.config.default_openai_provider() {
            crate::config::validate_official_model_selection(provider, upstream_model_id)
                .map_err(|error| GatewayError::BadRequest(error.to_string()))?;
        }
        Ok(super::ResolvedModelRoute::Provider {
            catalog_slug: catalog_slug.to_owned(),
            provider_id: endpoint.provider_id.clone(),
            upstream_model_id: upstream_model_id.to_owned(),
            native_responses: Some(Box::new(endpoint)),
            failover_entry: None,
        })
    }

    pub(crate) fn resolve_model_reference(
        &self,
        reference: &str,
    ) -> Result<super::ResolvedModelRoute, GatewayError> {
        if let Some(model) = reference.strip_prefix(crate::config::OFFICIAL_MODEL_PREFIX) {
            return self.default_model_route(reference, model);
        }
        let resolved = self.providers.resolve(reference).ok_or_else(|| {
            GatewayError::Other(
                crate::error::ModelUnavailable(format!("model is not routable: {reference}"))
                    .into(),
            )
        })?;
        self.bind_model_route(super::ResolvedModelRoute::Provider {
            catalog_slug: resolved.catalog_slug.to_owned(),
            provider_id: resolved.provider.id().to_owned(),
            upstream_model_id: resolved.upstream_model_id.to_owned(),
            native_responses: None,
            failover_entry: None,
        })
    }

    pub(crate) async fn resolve_responses_route(
        &self,
        model: &str,
        headers: &HeaderMap,
        body: &serde_json::Value,
    ) -> Result<super::ResolvedModelRoute, GatewayError> {
        if let Some(provider) = self
            .config
            .providers
            .iter()
            .find(|provider| provider.enabled && provider.codex_thread_title_model.is_some())
            && let Some(selected) = &provider.codex_thread_title_model
            && super::router::is_codex_thread_title(headers, body)?
        {
            let slug = crate::provider::catalog_model_slug(selected, &provider.id);
            // Explicit title mappings fail if unavailable; spending official
            // quota would violate the user's selected routing policy.
            return self.bind_model_route(
                super::ModelRouter::new(
                    &self.config.fusion_profiles,
                    &self.config.failover_routes,
                    &self.providers,
                )
                .resolve(&slug)?,
            );
        }
        let resolved = self.resolve_model_route(model).await;
        if resolved.is_err()
            && super::failover::route_by_entry(&self.config.failover_routes, model).is_none()
            && crate::provider::is_official_model_slug(model)
            && self.providers.resolve_known(model).is_none()
            && headers
                .get("x-codex-originator")
                .or_else(|| headers.get("originator"))
                .and_then(|value| value.to_str().ok())
                .is_some_and(|originator| originator.to_ascii_lowercase().starts_with("codex"))
            && let Ok(route) = self.default_model_route(model, model)
        {
            tracing::debug!(
                model,
                "using the Codex compatibility model alias without cached metadata"
            );
            return Ok(route);
        }
        resolved
    }

    pub(crate) fn resolved_provider_model(
        &self,
        catalog_slug: &str,
    ) -> Result<crate::provider::ResolvedProviderModel<'_>, GatewayError> {
        self.providers
            .resolve(catalog_slug)
            .or_else(|| {
                self.providers
                    .resolve_known(catalog_slug)
                    .filter(|resolved| {
                        resolved.provider.definition().enabled
                            && resolved.provider.definition().auxiliary_model_upstream
                            && resolved.model.is_some()
                    })
            })
            .ok_or_else(|| {
                GatewayError::Other(
                    crate::error::ModelUnavailable(format!(
                        "model is not routable: {catalog_slug}"
                    ))
                    .into(),
                )
            })
    }

    pub(crate) fn selected_messages_model(
        &self,
        requested_model: &str,
        catalog_slug: &str,
    ) -> Result<crate::provider::ResolvedProviderModel<'_>, GatewayError> {
        // The general review fallback can select the first available target.
        // Messages requires a unique selection unless a mapping chose it.
        let implicit_review = requested_model.eq_ignore_ascii_case(super::AUTO_REVIEW_MODEL_SLUG)
            && self
                .providers
                .resolve_auxiliary_model(super::AUTO_REVIEW_MODEL_SLUG)
                .is_none();
        let selected = if implicit_review {
            self.providers
                .resolve_native_model(requested_model)
                .filter(|model| model.catalog_slug == catalog_slug)
        } else {
            self.providers.resolve(catalog_slug)
        };
        selected.ok_or_else(|| {
            GatewayError::Other(
                crate::error::ModelUnavailable(format!("model is not routable: {catalog_slug}"))
                    .into(),
            )
        })
    }

    pub(super) fn web_search_enabled_for_target(
        &self,
        provider_id: &str,
        upstream_model_id: &str,
    ) -> bool {
        // Both request and catalog IDs can be aliases. Search evidence belongs
        // to the concrete provider and model selected for this attempt.
        self.config.enable_web_search_tool
            && self
                .web_search_capabilities
                .supports_model(&crate::provider::catalog_model_slug(
                    upstream_model_id,
                    provider_id,
                ))
    }

    pub(crate) fn custom_image_routes(
        &self,
        provider: &ProviderRuntime,
    ) -> Option<ImageRouteRegistry> {
        provider
            .image_generation_url()
            .is_some()
            .then(|| self.image_routes.for_provider(provider.id()))
    }

    pub(crate) async fn accepts_codex_oauth(&self, headers: &HeaderMap) -> bool {
        use crate::gateway_access::{LOOPBACK_PEER_HEADER, bearer_token};
        use subtle::ConstantTimeEq;

        if !self.config.accept_codex_oauth || !headers.contains_key(LOOPBACK_PEER_HEADER) {
            return false;
        }
        let Some(actual) = bearer_token(headers) else {
            return false;
        };
        let matches = |authorization: axum::http::HeaderValue| {
            authorization
                .to_str()
                .ok()
                .and_then(|value| value.strip_prefix("Bearer "))
                .is_some_and(|expected| bool::from(actual.as_bytes().ct_eq(expected.as_bytes())))
        };
        let Ok(((authorization, _), from_cache)) =
            self.upstream.official_inbound_auth_cached(false).await
        else {
            return false;
        };
        if matches(authorization) {
            return true;
        }
        // Only bypass the cache when the first check served a cached entry;
        // cold reads and Keychain lookups already read fresh credentials.
        from_cache
            && self
                .upstream
                .official_inbound_auth_cached(true)
                .await
                .is_ok_and(|((authorization, _), _)| matches(authorization))
    }

    pub(crate) async fn require_managed_client(
        &self,
        provider: &ProviderRuntime,
        headers: &HeaderMap,
    ) -> Result<(), GatewayError> {
        // A paired Mixin is a managed client. This marker is stripped at
        // ingress and is set only after checking its revocable device key.
        if !cfg!(feature = "client-auth")
            || !provider.uses_managed_auth_bridge()
            || headers.contains_key(crate::gateway_access::DEVICE_HEADER)
        {
            return Ok(());
        }
        if self
            .config
            .gateway_client_keys
            .authenticate(headers)
            .is_some()
            || self.accepts_codex_oauth(headers).await
        {
            return Ok(());
        }
        Err(GatewayError::Unauthorized)
    }

    pub(crate) async fn stream(
        &self,
        mut plan: RequestPlan,
        headers: &HeaderMap,
    ) -> Result<ResponseStream, GatewayError> {
        if let Some(run) = ContextRun::prepare(self, &plan.body, headers).await? {
            return run.stream(self.clone(), plan, headers.clone()).await;
        }
        self.send_round(&mut plan, headers)
            .await
            .map(|(stream, _)| stream)
    }

    pub(crate) async fn stream_and_return_body(
        &self,
        mut plan: RequestPlan,
        headers: &HeaderMap,
    ) -> Result<(ResponseStream, serde_json::Value), GatewayError> {
        if let Some(run) = ContextRun::prepare(self, &plan.body, headers).await? {
            let body = plan.body.clone();
            let stream = run.stream(self.clone(), plan, headers.clone()).await?;
            return Ok((stream, body));
        }
        self.send_round(&mut plan, headers).await
    }

    /// Apply the restored boundary only to plans that still carry the original
    /// client declarations. Explicit empty/replacement tools and tool-free
    /// internal plans retain their own policy.
    pub(super) fn bind_grant_catalog(&self, plan: &mut RequestPlan) {
        if let Some(catalog) = &self.grant_catalog
            && plan.body.get("tools").is_none()
            && plan.body["input"]
                .as_array()
                .is_some_and(|items| items.iter().any(crate::context::client_tools::is_inventory))
        {
            plan.live_catalog = Some(catalog.current.clone());
        }
    }

    /// Prepare and dispatch exactly one model request. The context loop calls
    /// this for every internal round; externally it covers the whole request.
    pub(crate) async fn send_round(
        &self,
        plan: &mut RequestPlan,
        headers: &HeaderMap,
    ) -> Result<(ResponseStream, serde_json::Value), GatewayError> {
        self.bind_grant_catalog(plan);
        let mut chain = self.plugins.gateway_hooks();
        if let Some(hooks) = chain.as_mut().filter(|h| h.needs_client_context()) {
            let mut client = self.plugin_client_context(&plan.target, headers, &plan.body);
            client["model"] = plan.body["model"].clone();
            hooks.bind_client_context(client);
        }
        let Some(hooks) = chain.as_mut().filter(|h| h.observes_round()) else {
            return self.route_round(plan, headers, chain.as_ref()).await;
        };
        let context =
            self.plugin_round_context(headers, &plan.body, hooks.client_context().clone());
        let requested = plan.body["model"].clone();
        let round = hooks.begin(context, &mut plan.body).await?;
        let (stream, body) = if plan.body["model"] != requested {
            // Resolve again through the enabled catalogue. Do not let a
            // mapping select a different credential owner, bypass a privacy
            // scope, recurse into another route or change the client alias.
            let denied = || GatewayError::Forbidden("plugin model mapping is not permitted".into());
            let name = plan.body["model"].as_str().ok_or_else(denied)?.to_owned();
            let body = plan.body.take();
            let mut mapped = super::failover::fallback_plan(self, &name, body, plan, headers)
                .map_err(|_| denied())?;
            if mapped.target.provider_id != plan.target.provider_id {
                return Err(denied());
            }
            mapped.downstream_model = plan
                .downstream_model
                .clone()
                .or_else(|| requested.as_str().map(str::to_owned));
            let body = mapped.body.take();
            self.dispatch_round(&mapped, body, headers, Some(hooks), false)
                .await?
        } else {
            self.route_round(plan, headers, Some(hooks)).await?
        };
        Ok((round.observe(stream), body))
    }

    async fn route_round(
        &self,
        plan: &mut RequestPlan,
        headers: &HeaderMap,
        hooks: Option<&crate::plugin_pipeline::GatewayHooks>,
    ) -> Result<(ResponseStream, serde_json::Value), GatewayError> {
        let route = super::failover::route_for(
            &self.config.failover_routes,
            self,
            &plan.target.provider_id,
            &plan.target.upstream_model_id,
            plan.target.failover_entry.as_deref(),
            plan.downstream_model
                .as_deref()
                .or_else(|| plan.body["model"].as_str()),
        );
        let mut body = std::mem::take(&mut plan.body);
        let Some(route) = route else {
            return self.dispatch_round(plan, body, headers, hooks, false).await;
        };
        let primary_model = route
            .source
            .strip_prefix(crate::config::OFFICIAL_MODEL_PREFIX);
        if primary_model.is_some() {
            plan.downstream_model = plan.downstream_model.take().or_else(|| {
                body.get("model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            });
        }
        let entry = route.entry_model();
        let turn = self.recent_fallbacks.begin(&entry);
        let first = turn.first;
        // A hint only reorders existing backup slots. Never preempt the primary
        // or the host's still-valid sticky failover selection.
        let preference = self
            .plugins
            .preferred_fallback(&route.source, &route.fallbacks)
            .filter(|i| *i != first);
        let remaining = preference
            .into_iter()
            .chain(
                (0..=route.fallbacks.len())
                    .filter(|slot| *slot != first && Some(*slot) != preference),
            )
            .peekable();
        let name = |slot: usize| {
            if slot == 0 {
                &route.source
            } else {
                &route.fallbacks[slot - 1]
            }
        };
        let mut slots = std::iter::once(first).chain(remaining).collect::<Vec<_>>();
        if let Some(hooks) = hooks
            && hooks.routes()
        {
            let seats = std::iter::once(&route.source)
                .chain(&route.fallbacks)
                .map(|model| self.routing_seat(model))
                .collect::<Vec<_>>();
            hooks
                .order(&route.source, &route.fallbacks, &mut slots, &seats)
                .await?;
        }
        super::failover::enforce_privacy_scope(self, &plan.target.provider_id, route, &mut slots)?;
        if let Some(access) = self.access.as_ref().filter(|a| a.limits.models.is_some()) {
            // A sticky fallback or a plug-in order must never elevate a key.
            slots.retain(|slot| {
                let Ok(super::ResolvedModelRoute::Provider {
                    provider_id,
                    upstream_model_id,
                    ..
                }) = self.resolve_model_reference(name(*slot))
                else {
                    return false;
                };
                access.limits.allows(&crate::provider::catalog_model_slug(
                    &upstream_model_id,
                    &provider_id,
                ))
            });
            if slots.is_empty() {
                return Err(GatewayError::Forbidden(
                    "no permitted model for this route".into(),
                ));
            }
        }
        let mut remaining = slots.into_iter().peekable();
        let mut slot = remaining.next().unwrap_or(first);
        let mut changed: Option<crate::config::FailoverSwitch> = None;
        let mut last_error = None;
        let mut remember = false;
        loop {
            let model = name(slot);
            let last = remaining.peek().is_none();
            let source_error = (slot == 0 && plan.target.failover_entry.is_some())
                .then(|| self.resolve_model_reference(model).err())
                .flatten();
            let deprioritized = source_error.is_none()
                && slot == 0
                && !last
                && self.plugins.is_target_deprioritized(
                    &plan.target.provider_id,
                    &plan.target.upstream_model_id,
                );
            let attempt = if let Some(error) = source_error {
                Err(error)
            } else if deprioritized {
                Err(GatewayError::Upstream(format!(
                    "model {}/{} deprioritized by native plugin health signal",
                    plan.target.provider_id, plan.target.upstream_model_id
                )))
            } else {
                // Keep one pristine input for retries. A skipped target needs no
                // copy, and the last target can consume the original directly.
                let mut input = if last { body.take() } else { body.clone() };
                if slot == 0 {
                    if let Some(model) = primary_model {
                        input["model"] = serde_json::Value::String(model.to_owned());
                    }
                    self.dispatch_round(plan, input, headers, hooks, !last)
                        .await
                } else {
                    match super::failover::fallback_plan(self, model, input, plan, headers) {
                        Ok(mut backup) => {
                            let body = std::mem::take(&mut backup.body);
                            self.dispatch_round(&backup, body, headers, hooks, !last)
                                .await
                        }
                        Err(error) => Err(error),
                    }
                }
            };
            match attempt {
                Ok((mut stream, body)) => {
                    // Observe the provider alone, never the synthetic switch announcement.
                    if slot == 0 || slot == first || remember {
                        stream =
                            self.recent_fallbacks
                                .on_completion(stream, entry.clone(), turn, slot);
                    }
                    if let Some(switch) = &mut changed {
                        switch.served = Some(model.clone());
                        if let (Some(failed), Some(error)) = (switch.failed.last(), &last_error) {
                            stream = super::failover::announce(stream, failed, model, error)?;
                        }
                    }
                    super::failover::record(entry, Some(model.clone()), changed).await;
                    return Ok((stream, body));
                }
                Err(error @ GatewayError::Forbidden(_)) => return Err(error),
                Err(error) => {
                    if slot != 0 && slot == first {
                        self.recent_fallbacks.withdraw(&entry, &turn);
                    }
                    if slot == 0 {
                        remember = !deprioritized && super::failover::temporary_error(&error);
                    }
                    changed
                        .get_or_insert_with(|| super::failover::switch(Vec::new(), None, &error))
                        .failed
                        .push(model.clone());
                    let Some(next) = remaining.next() else {
                        super::failover::record(entry, None, changed).await;
                        return Err(error);
                    };
                    tracing::warn!(
                        source = route.source,
                        failed = model,
                        fallback = name(next),
                        error_kind = crate::upstream::transport_log::safe_error_kind(&error),
                        "model failover"
                    );
                    last_error = Some(error);
                    slot = next;
                }
            }
        }
    }

    fn routing_seat(&self, name: &str) -> serde_json::Value {
        let Ok(super::ResolvedModelRoute::Provider {
            provider_id,
            upstream_model_id,
            ..
        }) = self.resolve_model_reference(name)
        else {
            return serde_json::json!({"target":name,"known":false});
        };
        let health = self
            .plugins
            .health_store()
            .status_for(&provider_id, &upstream_model_id);
        serde_json::json!({"target":name,"known":true,"provider_id":provider_id,"model_id":upstream_model_id,
            "health":health.as_ref().map(|row|row.status.as_str()),"expires_at_ms":health.as_ref().map(|row|row.expires_at_ms)})
    }

    async fn scoped_transport(
        &self,
        target: &UpstreamTarget,
        body: &mut serde_json::Value,
        headers: &HeaderMap,
        hooks: Option<&crate::plugin_pipeline::GatewayHooks>,
        has_fallback: bool,
        account: Option<String>,
    ) -> Result<Option<Self>, GatewayError> {
        let provider = self.providers.provider(&target.provider_id);
        let owns_fetch = provider
            .and_then(|p| p.definition().native_plugin_id.as_deref())
            .is_some_and(|id| self.plugins.has_custom_fetch(id));
        if account.is_none()
            && !owns_fetch
            && !hooks.is_some_and(crate::plugin_pipeline::GatewayHooks::wants_provider)
        {
            return Ok(None);
        }
        let origin = target
            .native_responses
            .as_ref()
            .map(|e| e.url.origin().ascii_serialization())
            .or_else(|| {
                provider.map(|p| {
                    p.api_url_for_model(&target.upstream_model_id)
                        .origin()
                        .ascii_serialization()
                })
            });
        let mut context = match hooks.filter(|h| h.client_context().is_object()) {
            Some(hooks) => hooks.client_context().clone(),
            None => self.plugin_client_context(target, headers, body),
        };
        context["model_id"] = serde_json::json!(target.upstream_model_id);
        context["provider_id"] = serde_json::json!(target.provider_id);
        context["request_id"] = serde_json::json!(
            hooks
                .map(|h| h.id().to_owned())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
        );
        context["origin"] = serde_json::json!(origin);
        context["has_fallback"] = serde_json::json!(has_fallback);
        let additions = if let Some(hooks) = hooks {
            hooks.provider(&context, body).await?
        } else {
            HeaderMap::new()
        };
        if owns_fetch {
            context["headers"] = serde_json::json!(
                additions
                    .iter()
                    .filter_map(|(name, v)| v.to_str().ok().map(|v| (name.as_str(), v)))
                    .collect::<std::collections::BTreeMap<_, _>>()
            );
        }
        let mut scoped = self.clone();
        Arc::make_mut(&mut scoped.upstream).bind_plugin_request(context, additions, account);
        Ok(Some(scoped))
    }

    // Local context expansion consumes verified IDs before dispatch.
    // Raw upstream IDs carry no device ownership evidence.
    pub(crate) fn check_continuation(
        headers: &HeaderMap,
        body: &serde_json::Value,
    ) -> Result<(), GatewayError> {
        if headers.contains_key(crate::gateway_access::DEVICE_HEADER)
            && !body["previous_response_id"].is_null()
        {
            return Err(GatewayError::BadRequest(
                "remote continuation requires a device context or full history".into(),
            ));
        }
        Ok(())
    }

    async fn dispatch_round(
        &self,
        plan: &RequestPlan,
        body: serde_json::Value,
        headers: &HeaderMap,
        hooks: Option<&crate::plugin_pipeline::GatewayHooks>,
        has_fallback: bool,
    ) -> Result<(ResponseStream, serde_json::Value), GatewayError> {
        let target = &plan.target;
        Self::check_continuation(headers, &body)?;
        if self.access.as_ref().is_some_and(|access| {
            !access.limits.allows(&crate::provider::catalog_model_slug(
                &target.upstream_model_id,
                &target.provider_id,
            ))
        }) {
            return Err(GatewayError::Forbidden(
                "model outside the granted selection".into(),
            ));
        }
        // Do not ferry one gateway's device requests into another one, even
        // when a local route picked the second gateway as a fallback.
        if headers.contains_key(crate::gateway_access::DEVICE_HEADER)
            && self
                .providers
                .provider(&target.provider_id)
                .is_some_and(|provider| provider.definition().is_remote_mixin())
        {
            return Err(GatewayError::Forbidden(
                "remote Mixin relay is disabled".to_owned(),
            ));
        }
        let account = if let Some(hooks) = hooks.filter(|h| h.selects_account()) {
            let owner = self
                .providers
                .provider(&target.provider_id)
                .and_then(|p| p.definition().native_plugin_id.as_deref());
            let seats = match owner {
                Some(plugin_id) => {
                    self.plugins
                        .account_seats(plugin_id, &target.provider_id)
                        .await?
                }
                None => Vec::new(),
            };
            hooks
                .select_account(&target.provider_id, &target.upstream_model_id, &seats)
                .await?
        } else {
            None
        };
        let mut body = prepare_body(body, target).await?;
        if let Some(catalog) = &plan.live_catalog
            && target.native_responses.is_none()
            && plan.native_messages.is_none()
            && self
                .providers
                .provider(&target.provider_id)
                .is_some_and(|p| p.translates_client_tools(&target.upstream_model_id))
        {
            catalog.project(&mut body)?;
        }
        // Mixin 1.1 dynamic request hook runs once per dispatched target on the
        // canonical request body, before protocol conversion and before any
        // 413 retry so a rewritten body is never rewritten twice.
        self.plugins
            .apply_gateway_request_hooks(&target.provider_id, &target.upstream_model_id, &mut body)
            .await?;
        let scoped = self
            .scoped_transport(target, &mut body, headers, hooks, has_fallback, account)
            .await?;
        let executor = scoped.as_ref().unwrap_or(self);
        // Preserve the prepared request only when a guard can request a
        // replay. Never run a request mutation twice or reuse a signed body.
        let guarded = hooks.is_some_and(crate::plugin_pipeline::GatewayHooks::guards_attempt);
        let mut replay = guarded.then(|| body.clone());
        let (mut stream, body, metadata) = loop {
            let metadata = ((guarded || has_fallback) && target.native_responses.is_none())
                .then(UpstreamAttemptMetadata::guarded);
            // A transport future contains all provider protocols. Keep one
            // heap allocation at the attempt boundary instead of embedding
            // it in every enclosing route, context turn and Fusion step.
            // Otherwise a nested tool continuation exceeds the worker stack.
            let (stream, returned) =
                Box::pin(executor.dispatch_attempt(plan, body, headers, metadata.clone())).await?;
            let Some(guard) = hooks.filter(|_| guarded) else {
                break (stream, returned, metadata);
            };
            let (stream, reported) =
                super::failover::inspect_prefix(stream, metadata.as_ref()).await?;
            let decision = guard
                .attempt(
                    &target.provider_id,
                    &target.upstream_model_id,
                    reported.as_deref(),
                    replay.is_none(),
                )
                .await?;
            match decision {
                AttemptDecision::Accept => break (stream, returned, metadata),
                AttemptDecision::Reject => {
                    return Err(GatewayError::Forbidden(
                        "upstream response rejected by plugin policy".into(),
                    ));
                }
                AttemptDecision::Failover => {
                    return Err(GatewayError::Upstream("plugin requested failover".into()));
                }
                AttemptDecision::Retry => {
                    drop(stream);
                    body = replay.take().ok_or_else(|| {
                        GatewayError::Upstream("plugin response retry limit reached".into())
                    })?;
                    tracing::info!(provider_id=%target.provider_id,model_id=%target.upstream_model_id,"retrying before response delivery");
                }
            }
        };
        if target.native_responses.is_some()
            && let Some(model) = plan.downstream_model.as_deref()
            && model != target.upstream_model_id
        {
            stream = rewrite_response_model(stream, model.to_owned());
        }
        if let Some(hooks) = hooks {
            stream = hooks
                .clone()
                .wrap(stream, &target.provider_id, &target.upstream_model_id);
        }
        if has_fallback {
            stream = super::failover::first_output(stream, metadata.as_ref()).await?;
        }
        // The failover gate discards the entire prefix of a rejected attempt.
        // Only a paired Mixin can opt in. Use the same public origin as
        // discovery, never upstream endpoints, credentials or request data.
        if headers.contains_key(crate::gateway_access::DEVICE_HEADER)
            && headers
                .get(crate::provider::remote::ROUTE_HEADER)
                .is_some_and(|value| value == "1")
        {
            let slug =
                crate::provider::catalog_model_slug(&target.upstream_model_id, &target.provider_id);
            if let Some(published) = self.providers.resolve(&slug)
                && published.provider.id() == target.provider_id
                && published.upstream_model_id == target.upstream_model_id
                && published.catalog_slug == slug
                && let Some(model) = published.model
                && let Some(origin) = crate::provider::ModelOrigin::from_catalog(
                    published.provider.definition(),
                    model,
                    || {
                        self.cache_shapes
                            .usage()
                            .prices
                            .lookup_or_else(&model.id, |_| None)
                    },
                )
            {
                let name = crate::provider::remote::ROUTE_EVENT;
                let event = encode_event(
                    name,
                    &crate::provider::remote::RouteReceipt {
                        kind: name.to_owned(),
                        model: slug,
                        origin: Some(origin),
                    },
                )?;
                stream = futures_util::stream::once(async move { Ok(event) })
                    .chain(stream)
                    .boxed();
            }
        }
        Ok((stream, body))
    }

    /// Charge the resolved provider, including each executed failover or
    /// Fusion member. Unrestricted requests take no lock and perform no I/O.
    pub(crate) async fn prepare_budget(
        &self,
        provider_id: &str,
        model_id: &str,
        body: &mut serde_json::Value,
        compact: bool,
    ) -> Result<Option<crate::upstream::SendBudget>, GatewayError> {
        let Some(access) = self
            .access
            .as_ref()
            .filter(|access| access.meters.iter().any(|m| m.matches(provider_id)))
        else {
            return Ok(None);
        };
        let tokens = access
            .meters
            .iter()
            .any(|m| m.matches(provider_id) && m.unit == crate::gateway_access::BudgetUnit::Tokens);
        if tokens && compact {
            // Native compaction has no output cap or comparable usage receipt.
            return Err(GatewayError::Forbidden(
                "native compaction cannot enforce a token budget".into(),
            ));
        }
        let requested = body["max_output_tokens"].as_u64().unwrap_or_else(|| {
            let declared = self
                .providers
                .provider(provider_id)
                .and_then(|p| p.model_max_output_tokens(model_id))
                .unwrap_or(self.config.default_max_tokens);
            self.output_limits
                .default_for(provider_id, model_id, declared)
        });
        let owner = provider_id.to_owned();
        let id = access.id.clone();
        // Serialize large prompts on the blocking worker and do not copy
        // their media payloads. A request-only budget needs no token count.
        let mut budget = crate::upstream::SendBudget {
            id,
            owner,
            input: 0,
            output: requested,
            debit: Arc::default(),
        };
        if tokens {
            let request = body.take();
            let (planned, request) = tokio::task::spawn_blocking(move || {
                budget.input = crate::context::types::estimate_item_tokens(&request);
                let preview = crate::config::devices::reserve(
                    &budget.id,
                    &budget.owner,
                    budget.input,
                    requested,
                    true,
                );
                ((budget, preview), request)
            })
            .await
            .map_err(anyhow::Error::from)?;
            *body = request;
            budget = planned.0;
            let preview = planned
                .1?
                .ok_or_else(crate::upstream::SendBudget::exhausted)?;
            if let Some(limit) = preview.output_limit {
                budget.output = limit;
                body["max_output_tokens"] = serde_json::json!(limit);
            }
        }
        Ok(Some(budget))
    }

    async fn dispatch_attempt(
        &self,
        plan: &RequestPlan,
        mut body: serde_json::Value,
        headers: &HeaderMap,
        metadata: Option<UpstreamAttemptMetadata>,
    ) -> Result<(ResponseStream, serde_json::Value), GatewayError> {
        let target = &plan.target;
        let mut scoped;
        let executor = if let Some(budget) = self
            .prepare_budget(
                &target.provider_id,
                &target.upstream_model_id,
                &mut body,
                false,
            )
            .await?
        {
            scoped = self.clone();
            Arc::make_mut(&mut scoped.cache_shapes).token_debit = Some(budget.debit.clone());
            Arc::make_mut(&mut scoped.upstream).budget = Some(budget);
            &scoped
        } else {
            self
        };
        match &target.native_responses {
            Some(endpoint) => {
                let catalog_slug = plan
                    .downstream_model
                    .as_deref()
                    .or_else(|| body.get("model").and_then(serde_json::Value::as_str))
                    .unwrap_or(&target.upstream_model_id);
                let real_request = self.warmup.note_official(
                    &body,
                    &target.upstream_model_id,
                    catalog_slug,
                    headers,
                );
                let (stream, body) = executor
                    .stream_official_with_transport(
                        endpoint,
                        &target.upstream_model_id,
                        headers,
                        body,
                        true,
                    )
                    .await
                    .inspect_err(|error| {
                        crate::upstream::transport_log::log_provider_failure(
                            &endpoint.provider_id,
                            &target.catalog_slug,
                            &target.upstream_model_id,
                            crate::provider::ProviderProtocol::OpenAiResponses,
                            error,
                        );
                    })?;
                let stream = self.warmup.track_real_stream(stream, real_request);
                Ok((stream, body))
            }
            None => {
                executor
                    .stream_provider(
                        body,
                        ProviderStreamPlan {
                            downstream_model: plan.downstream_model.as_deref(),
                            catalog_slug: &target.catalog_slug,
                            provider_id: &target.provider_id,
                            upstream_model_id: &target.upstream_model_id,
                            routing: target.routing.as_ref(),
                            native_messages: plan.native_messages.as_ref(),
                        },
                        headers,
                        metadata,
                    )
                    .await
            }
        }
    }

    pub(crate) async fn stream_official(
        &self,
        endpoint: &crate::upstream::BoundResponsesEndpoint,
        upstream_model_id: &str,
        headers: &HeaderMap,
        body: serde_json::Value,
    ) -> Result<(ResponseStream, serde_json::Value), GatewayError> {
        self.stream_official_with_transport(endpoint, upstream_model_id, headers, body, false)
            .await
    }

    async fn stream_official_with_transport(
        &self,
        endpoint: &crate::upstream::BoundResponsesEndpoint,
        upstream_model_id: &str,
        headers: &HeaderMap,
        mut body: serde_json::Value,
        prefer_websocket: bool,
    ) -> Result<(ResponseStream, serde_json::Value), GatewayError> {
        body["model"] = serde_json::Value::String(upstream_model_id.to_owned());
        let body = restore_official_body(body);
        let mut body = super::prepare_compaction_replay(body, true).await?;
        let required = self
            .plugins
            .requires_official_plan(&endpoint.provider_id, upstream_model_id);
        let original = required.then(|| body.clone());
        let redaction = if required {
            // `input[].type == "reasoning"` items carry upstream-issued
            // `encrypted_content` that no rule can read (the walker skips it), and
            // Codex forks a thread for title generation by replaying exactly these
            // items. Rejecting them broke every new thread title, so this one shape
            // is exempted; any other non-empty `encrypted*` payload stays fatal
            // because `docs/collaboration-encrypted-content.md` shows plaintext can
            // land there (agent_message content blocks).
            if body["stream"] == false
                || body["previous_response_id"].is_string()
                || contains_uninspectable_policy_input(&body)
            {
                return Err(GatewayError::BadRequest(
                    "required request policy cannot inspect this official Responses request".into(),
                ));
            }
            let routing = stable_session_routing(headers, &body)?;
            let session = routing
                .as_ref()
                .map_or("default", |route| route.session_id.as_str());
            self.plugins
                .before_official_request(&endpoint.provider_id, session, &mut body)
                .await?
        } else {
            None
        };
        let model = body
            .get("model")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("official")
            .to_owned();
        let routing = stable_session_routing(headers, &body)?;
        let observation =
            self.official_prefix_observation(endpoint, upstream_model_id, headers, &body)?;
        let (affinity_headers, saved_cache_key) =
            crate::upstream::prepare_official_session_affinity(
                headers,
                &mut body,
                routing.as_ref().map(|route| route.hash_key.as_str()),
            );
        let (mut upstream, mut body, plaintext_collaboration) = self
            .upstream
            .send_official_responses(endpoint, &affinity_headers, body, prefer_websocket)
            .await?;
        if upstream.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
            let (fallback_body, stats) =
                normalize_provider_images_for_fallback(body.clone()).await?;
            if stats.normalized_images > 0 && stats.saved_bytes > 0 {
                tracing::warn!(
                    normalized_images = stats.normalized_images,
                    saved_image_bytes = stats.saved_bytes,
                    "retrying official responses stream after 413 with aggressively compressed images"
                );
                self.plugins
                    .record_retry(&endpoint.provider_id, upstream_model_id, 413);
                upstream = self
                    .upstream
                    .send_official_responses(endpoint, &affinity_headers, fallback_body, false)
                    .await?
                    .0;
            }
        }
        saved_cache_key.restore(&mut body);
        let status = upstream.status();
        if !status.is_success() {
            self.plugins.record_request_failure(
                &endpoint.provider_id,
                &model,
                upstream_model_id,
                Some(status.as_u16()),
                "official_http_error".into(),
            );
            return Err(crate::upstream::body::response_error(
                upstream,
                "official responses endpoint",
            )
            .await?);
        }
        let stream = if plaintext_collaboration {
            super::responses::map_openai_responses_sse(
                crate::gateway::observe_upstream_cache_usage(upstream.bytes_stream(), observation),
                model.clone(),
                model.clone(),
                true,
            )
        } else {
            let upstream_model_id_for_stream = model.clone();
            async_stream::stream! {
                let upstream = crate::gateway::observe_upstream_cache_usage(
                    upstream.bytes_stream(),
                    observation,
                );
                tokio::pin!(upstream);
                while let Some(chunk) = upstream.next().await {
                    match chunk {
                        Ok(bytes) => yield Ok::<Bytes, Infallible>(bytes),
                        Err(error) => {
                            let event = encode_event(
                                "response.failed",
                                &crate::protocol::sse::response_failed_payload(
                                    None,
                                    Some(upstream_model_id_for_stream.as_str()),
                                    error.to_string(),
                                    "server_error",
                                ),
                            )
                            .expect("official failure event is serializable");
                            yield Ok(event);
                            break;
                        }
                    }
                }
            }
            .boxed()
        };
        let stream = if required || self.plugins.observes_official() {
            self.plugins.wrap_response_stream(
                stream,
                &endpoint.provider_id,
                &model,
                upstream_model_id,
                redaction,
            )
        } else {
            stream
        };
        Ok((stream, original.unwrap_or(body)))
    }

    /// Send an official request, returning the raw response plus its prefix
    /// observation so the server layer can wrap it with passthrough status.
    pub(crate) async fn send_official(
        &self,
        endpoint: &crate::upstream::BoundResponsesEndpoint,
        upstream_model_id: &str,
        headers: &HeaderMap,
        mut body: serde_json::Value,
    ) -> Result<OfficialSendResult, GatewayError> {
        Self::check_continuation(headers, &body)?;
        // Guard raw passthrough independently of planning, including a plan activated
        // between route selection and actual dispatch.
        if self.plugins.requires_request_policy(&endpoint.provider_id) {
            return Err(GatewayError::BadRequest(
                "required request policy cannot inspect an official passthrough request".into(),
            ));
        }
        body["model"] = serde_json::Value::String(upstream_model_id.to_owned());
        let body = restore_official_body(body);
        let mut body = super::prepare_compaction_replay(body, true).await?;
        let routing = stable_session_routing(headers, &body)?;
        let observation =
            self.official_prefix_observation(endpoint, upstream_model_id, headers, &body)?;
        let (affinity_headers, _saved_cache_key) =
            crate::upstream::prepare_official_session_affinity(
                headers,
                &mut body,
                routing.as_ref().map(|route| route.hash_key.as_str()),
            );
        let (mut response, body, plaintext_collaboration) = self
            .upstream
            .send_official_responses(endpoint, &affinity_headers, body, true)
            .await?;
        if response.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
            let (fallback_body, stats) = normalize_provider_images_for_fallback(body).await?;
            if stats.normalized_images > 0 && stats.saved_bytes > 0 {
                tracing::warn!(
                    normalized_images = stats.normalized_images,
                    saved_image_bytes = stats.saved_bytes,
                    "retrying official responses request after 413 with aggressively compressed images"
                );
                response = self
                    .upstream
                    .send_official_responses(endpoint, &affinity_headers, fallback_body, false)
                    .await?
                    .0;
            }
        }
        Ok(OfficialSendResult {
            response,
            observation,
            plaintext_collaboration,
        })
    }

    pub(crate) fn default_responses_endpoint(
        &self,
    ) -> Result<crate::upstream::BoundResponsesEndpoint, GatewayError> {
        self.upstream
            .default_responses_endpoint()
            .map_err(GatewayError::Other)
    }

    pub(crate) fn official_prefix_observation(
        &self,
        endpoint: &crate::upstream::BoundResponsesEndpoint,
        upstream_model_id: &str,
        headers: &HeaderMap,
        body: &serde_json::Value,
    ) -> Result<Option<PrefixObservation>, GatewayError> {
        let model = body
            .get("model")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| GatewayError::BadRequest("missing model".to_owned()))?;
        let routing = stable_session_routing(headers, body)?;
        Ok(record_provider_prefix(
            &self.cache_shapes,
            &endpoint.provider_id,
            model,
            upstream_model_id,
            routing.as_ref(),
            &self.usage_agent(headers),
            CacheShape::from_openai_responses(body),
        ))
    }

    async fn stream_provider(
        &self,
        mut body: serde_json::Value,
        plan: ProviderStreamPlan<'_>,
        headers: &HeaderMap,
        metadata: Option<UpstreamAttemptMetadata>,
    ) -> Result<(ResponseStream, serde_json::Value), GatewayError> {
        let first = stream_provider_attempt(
            self,
            ProviderResponseRequest {
                body: &mut body,
                catalog_slug: plan.catalog_slug,
                provider_id: plan.provider_id,
                upstream_model_id: plan.upstream_model_id,
                routing: plan.routing,
                downstream_model: plan.downstream_model,
                headers,
                native_messages: plan.native_messages,
                authorized_control_plane: false,
            },
            metadata.clone(),
        )
        .await;
        let Err(error @ GatewayError::UpstreamStatus { status, .. }) = first else {
            return first.map(|stream| (stream, body));
        };
        if status != reqwest::StatusCode::PAYLOAD_TOO_LARGE {
            return Err(error);
        }
        // Callers retain the prepared history, not the retry-only image encoding.
        let (mut fallback_body, stats) =
            normalize_provider_images_for_fallback(body.clone()).await?;
        if stats.normalized_images == 0 || stats.saved_bytes == 0 {
            return Err(error);
        }
        tracing::warn!(
            provider_id = plan.provider_id,
            upstream_model_id = plan.upstream_model_id,
            normalized_images = stats.normalized_images,
            saved_image_bytes = stats.saved_bytes,
            "retrying provider request after 413 with aggressively compressed images"
        );
        stream_provider_attempt(
            self,
            ProviderResponseRequest {
                body: &mut fallback_body,
                catalog_slug: plan.catalog_slug,
                provider_id: plan.provider_id,
                upstream_model_id: plan.upstream_model_id,
                routing: plan.routing,
                downstream_model: plan.downstream_model,
                headers,
                native_messages: plan.native_messages,
                authorized_control_plane: false,
            },
            metadata,
        )
        .await
        .map(|stream| (stream, body))
    }
}

fn contains_opaque_policy_input(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(items) => items.iter().any(contains_opaque_policy_input),
        serde_json::Value::Object(fields) => fields.iter().any(|(key, value)| {
            is_opaque_policy_field(key, value) || contains_opaque_policy_input(value)
        }),
        _ => false,
    }
}

/// Fail-closed opaque-payload scan with one exemption: top-level `input[]` items
/// of type `reasoning` may carry a string `encrypted_content`, which is upstream
/// ciphertext that no rule can read and which Codex replays when it forks a thread
/// for title generation. Every other non-empty `encrypted*` payload is still
/// fatal, because `docs/collaboration-encrypted-content.md` shows plaintext can
/// land there (agent_message content blocks).
fn contains_uninspectable_policy_input(body: &serde_json::Value) -> bool {
    let outside_input = body.as_object().is_some_and(|fields| {
        fields
            .iter()
            .filter(|(key, _)| key.as_str() != "input")
            .any(|(_, value)| contains_opaque_policy_input(value))
    });
    let inside_input = match body.get("input") {
        Some(serde_json::Value::Array(items)) => items.iter().any(|item| {
            let upstream_reasoning = item.as_object().is_some_and(|fields| {
                fields.get("type").and_then(|v| v.as_str()) == Some("reasoning")
                    && fields
                        .get("encrypted_content")
                        .is_some_and(serde_json::Value::is_string)
            });
            item.as_object().is_none_or(|fields| {
                fields.iter().any(|(key, value)| {
                    !(upstream_reasoning && key == "encrypted_content")
                        && (is_opaque_policy_field(key, value)
                            || contains_opaque_policy_input(value))
                })
            })
        }),
        Some(input) => contains_opaque_policy_input(input),
        None => false,
    };
    outside_input || inside_input
}

/// Boolean `encrypted` values are tool-schema annotations, not payloads.
fn is_opaque_policy_field(key: &str, value: &serde_json::Value) -> bool {
    matches!(
        key,
        "encrypted_content" | "encrypted_function_args" | "encrypted"
    ) && match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) => false,
        serde_json::Value::String(text) => !text.is_empty(),
        serde_json::Value::Array(items) => !items.is_empty(),
        serde_json::Value::Object(fields) => !fields.is_empty(),
        _ => true,
    }
}

/// The official backend is a Responses endpoint of its own, not a policy
/// provider, but the context loop still stages Mixin's guidance in the
/// body-level sidecar field. Folding it back here keeps that internal
/// bookkeeping off the wire, where the upstream rejects it as an unknown
/// parameter.
fn restore_official_body(mut body: serde_json::Value) -> serde_json::Value {
    super::system_prompt::apply(&mut body);
    body
}

/// Protocol preparation that every outbound model request needs. Kept apart
/// from dispatch so the context loop can rebuild the body on each round.
async fn prepare_body(
    body: serde_json::Value,
    target: &UpstreamTarget,
) -> Result<serde_json::Value, GatewayError> {
    if target.native_responses.is_none() {
        return prepare_provider_body(body).await;
    }
    let (body, image_stats) = normalize_provider_images_blocking(body).await?;
    if image_stats.normalized_images > 0 || image_stats.omitted_tool_images > 0 {
        tracing::info!(
            normalized_images = image_stats.normalized_images,
            omitted_tool_images = image_stats.omitted_tool_images,
            saved_image_bytes = image_stats.saved_bytes,
            "normalized official image payloads for cache-stable replay"
        );
    }
    Ok(body)
}

async fn prepare_provider_body(body: serde_json::Value) -> Result<serde_json::Value, GatewayError> {
    let mut body = super::prepare_compaction_replay(body, false).await?;
    let rewritten_outputs = rewrite_named_unpaired_function_outputs(&mut body);
    if rewritten_outputs > 0 {
        tracing::info!(
            rewritten_outputs,
            "rewrote named function outputs without call ids as user messages"
        );
    }
    let (body, image_stats) = normalize_provider_images_blocking(body).await?;
    if image_stats.normalized_images > 0 || image_stats.omitted_tool_images > 0 {
        tracing::info!(
            normalized_images = image_stats.normalized_images,
            omitted_tool_images = image_stats.omitted_tool_images,
            saved_image_bytes = image_stats.saved_bytes,
            "normalized provider image payloads for cache-stable replay"
        );
    }
    Ok(body)
}

fn rewrite_named_unpaired_function_outputs(body: &mut serde_json::Value) -> usize {
    let Some(items) = body
        .get_mut("input")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return 0;
    };
    let mut rewritten = 0;
    for item in items {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        if object.get("type").and_then(serde_json::Value::as_str) != Some("function_call_output")
            || object
                .get("call_id")
                .is_some_and(|call_id| !call_id.is_null())
            || object
                .get("name")
                .and_then(serde_json::Value::as_str)
                .is_none_or(str::is_empty)
        {
            continue;
        }
        let Some(output) = object.remove("output") else {
            continue;
        };
        *item = serde_json::json!({
            "type": "message",
            "role": "user",
            "content": output,
        });
        rewritten += 1;
    }
    rewritten
}

fn rewrite_response_model(mut stream: ResponseStream, downstream_model: String) -> ResponseStream {
    let virtual_route = super::router::virtual_route_id(&downstream_model).is_some();
    let rewritten = async_stream::stream! {
        let mut decoder = SseDecoder::default();
        while let Some(chunk) = stream.next().await {
            let bytes = match chunk {
                Ok(bytes) => bytes,
                Err(never) => match never {},
            };
            for event in decoder.push(&bytes) {
                let event_name = event.event.as_deref().unwrap_or("message");
                let named = event_contains_response_metadata(event_name);
                let route_metadata = virtual_route && event_name == "message"
                    && (event.data.contains("\"response\"") || event.data.contains("\\u"));
                if !named && !route_metadata {
                    yield Ok::<Bytes, Infallible>(encode_raw_event(event_name, &event.data));
                    continue;
                }
                match serde_json::from_str::<serde_json::Value>(&event.data) {
                    Ok(mut payload) => {
                        if (named || payload["type"].as_str().is_some_and(event_contains_response_metadata))
                            && let Some(response) = payload.get_mut("response").filter(|value| value.is_object())
                        {
                            response["model"] =
                                serde_json::Value::String(downstream_model.clone());
                        }
                        yield Ok::<Bytes, Infallible>(encode_event(event_name, &payload)
                            .expect("rewritten official event is serializable"));
                    }
                    Err(_) => yield Ok(encode_raw_event(event_name, &event.data)),
                }
            }
        }
        if !decoder.remaining().is_empty() {
            yield Ok(Bytes::copy_from_slice(decoder.remaining()));
        }
    };
    rewritten.boxed()
}
