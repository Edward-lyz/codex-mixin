//! Upstream transport: request preparation, provider/official sends, auth
//! runtimes, and protocol-related retries.
//!
//! This module owns no inbound server state and no routing. Callers pass the
//! exact providers and headers they need; `server` and `gateway` both call
//! into it. It never depends on `server`, `gateway`, `fusion`, or `cli`.

use anyhow::Context;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::header;
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use reqwest::Client;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::GatewayConfig;
use crate::error::GatewayError;
use crate::provider::auth::ducx::DucxRuntime;
use crate::provider::{ProviderProtocol, ProviderRuntime};

mod agy;
pub(crate) mod body;
mod claude_code;
mod ducx;
mod http_compression;
mod kiro;
mod official;
mod plugin_request;
pub(crate) use plugin_request::resolve_native_plugin_request;
mod responses_websocket;
mod retrier;
pub(crate) use retrier::new_anthropic_recovery_session;
pub(crate) mod subscription;
pub(crate) mod transport_log;
pub(crate) mod websocket;
use transport_log::{OfficialTransport, TransportTrace, attach_trace, take_trace};

pub(crate) use official::{
    BoundResponsesEndpoint, CachedOfficialAuth, FORWARDED_OFFICIAL_HEADERS,
    forward_official_headers, normalize_official_responses_body, prepare_official_session_affinity,
    responses_lite_frame_headers, uses_responses_lite,
};

pub type AnthropicByteStream = BoxStream<'static, Result<Bytes, reqwest::Error>>;

const ANTHROPIC_FAST_BETA: &str = "fast-mode-2026-02-01";

enum AnthropicStreamDisposition {
    Ready(AnthropicByteStream),
    RetryHostedWebSearch,
}

type OfficialAuthSlot = Arc<tokio::sync::Mutex<Option<CachedOfficialAuth>>>;

/// Both delivery modes consume the same custom Responses SSE protocol.
/// Only the deadline differs. This extension never goes on the wire.
#[derive(Clone, Copy)]
pub(crate) enum CustomResponsesTimeout {
    ReadIdle(std::time::Duration),
    Total(std::time::Duration),
}

#[derive(Clone)]
pub(crate) struct SendBudget {
    pub id: String,
    pub owner: String,
    pub input: u64,
    pub output: u64,
    pub debit: Arc<crate::config::devices::TokenDebit>,
}

impl SendBudget {
    pub(crate) fn exhausted() -> GatewayError {
        GatewayError::UpstreamStatus {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            body: json!({"error":{"code":"budget_exhausted","message":"not enough assigned budget for this request"}}).to_string(),
            content_type: Some(header::HeaderValue::from_static("application/json")),
            context: "Mixin access budget".into(),
        }
    }
}

/// Request-local values borrowed across send attempts, never client defaults.
#[derive(Clone, Copy, Default)]
pub(crate) struct ProviderRequestMetadata<'a> {
    pub(crate) hash_key: Option<&'a str>,
    pub(crate) context_key: Option<&'a str>,
    pub(crate) user_agent: Option<&'a header::HeaderValue>,
}

/// Transport + auth runtime shared by every upstream send path.
#[derive(Clone)]
pub(crate) struct UpstreamAccess {
    // Populated only on a per-attempt clone, never on the reusable client.
    pub(crate) budget: Option<SendBudget>,
    plugin_context: Value,
    plugin_account: Option<String>,
    plugin_headers: reqwest::header::HeaderMap,
    config: Arc<GatewayConfig>,
    client: Client,
    responses_stream_client: Option<Client>,
    official_client: Client,
    official_ech: Arc<crate::ech::OfficialEch>,
    provider_ech: Arc<HashMap<String, crate::ech::OfficialEch>>,
    official_direct_client: Arc<tokio::sync::OnceCell<Client>>,
    official_auth_cache: OfficialAuthSlot,
    official_account_auth: Arc<tokio::sync::Mutex<HashMap<PathBuf, OfficialAuthSlot>>>,
    subscription_probes: Arc<tokio::sync::Mutex<HashMap<String, Arc<subscription::Probe>>>>,
    managed_auth_runtimes: Arc<tokio::sync::Mutex<HashMap<String, Arc<DucxRuntime>>>>,
    gzip_support: Arc<tokio::sync::Mutex<HashMap<reqwest::Url, bool>>>,
    direct_history: crate::provider::tunnel::codec::History,
    responses_websockets: Arc<tokio::sync::Mutex<responses_websocket::ResponsesWebSockets>>,
    proxy_selection: crate::platform::proxy::ProxySelection,
    claude_code: Arc<claude_code::ClaudeCodeSessions>,
    agy: Arc<agy::AgySessions>,
    agy_workers: Arc<tokio::sync::Semaphore>,
    plugins: Arc<crate::plugin_pipeline::PluginPipeline>,
}

impl UpstreamAccess {
    /// False means the live recipient went away before the reservation.
    /// Never detach a cancelled debit: the ledger task tells us whether it
    /// crossed the commit point, so a replacement cannot spend twice.
    async fn charge_send(
        &self,
        interrupted: Option<&CancellationToken>,
    ) -> Result<bool, GatewayError> {
        if interrupted.is_some_and(CancellationToken::is_cancelled) {
            return Ok(false);
        }
        let Some(budget) = self.budget.clone() else {
            return Ok(true);
        };
        // Parent cancellation reaches the ledger synchronously. Dropping a
        // single send must only cancel its child, never the resident CLI.
        let cancelled = interrupted
            .map(CancellationToken::child_token)
            .unwrap_or_default();
        let _guard = cancelled.clone().drop_guard();
        let live_tool = interrupted.is_some();
        let deadline = retrier::recovery_budget_deadline();
        let fallback_error = retrier::recovery_budget_fallback_error();
        tokio::task::spawn_blocking(move || -> Result<bool, GatewayError> {
            if cancelled.is_cancelled() {
                return Ok(false);
            }
            let mut slot = budget
                .debit
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // No usage was returned for the previous rejected attempt.
            slot.take();
            if live_tool {
                tracing::debug!("reserving device budget for live tool results");
            }
            match crate::config::devices::reserve_cancellable(
                &budget.id,
                &budget.owner,
                budget.input,
                budget.output,
                &cancelled,
                deadline,
            ) {
                Ok(Some(reservation)) => {
                    *slot = reservation.debit;
                    Ok(true)
                }
                // True device-budget exhaustion keeps the local budget error so
                // routing and diagnostics do not blame the upstream for it.
                Ok(None) => Err(SendBudget::exhausted()),
                Err(err) => {
                    if err
                        .downcast_ref::<crate::config::devices::ChargeGuardRefused>()
                        .is_some()
                    {
                        if cancelled.is_cancelled() {
                            return Ok(false);
                        }
                        Err(fallback_error.unwrap_or_else(SendBudget::exhausted))
                    } else {
                        Err(err.into())
                    }
                }
            }
        })
        .await
        .map_err(anyhow::Error::from)?
    }

    pub(crate) fn bind_plugin_request(
        &mut self,
        context: Value,
        headers: reqwest::header::HeaderMap,
        account: Option<String>,
    ) {
        self.plugin_account = account;
        self.plugin_context = context;
        self.plugin_headers = headers;
    }
    pub(crate) fn new(
        config: Arc<GatewayConfig>,
        proxy_selection: crate::platform::proxy::ProxySelection,
        plugins: Arc<crate::plugin_pipeline::PluginPipeline>,
    ) -> anyhow::Result<Self> {
        // Keep plaintext device keys off proxies in both inference pools.
        // Match the paired origin, including the port, even for streaming calls.
        let direct_origins = config
            .providers
            .iter()
            .filter(|p| p.is_remote_mixin())
            .map(|p| reqwest::Url::parse(&p.base_url))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|url| url.scheme() == "http")
            .map(|url| url.origin())
            .collect::<Vec<_>>();
        let provider_client = || {
            let selection = proxy_selection.clone();
            let direct = direct_origins.clone();
            Client::builder()
                .proxy(reqwest::Proxy::custom(move |url| {
                    if !direct.is_empty() && direct.contains(&url.origin()) {
                        return None;
                    }
                    selection.select(url.scheme(), url.host_str()?, url.port_or_known_default()?)
                }))
                .pool_max_idle_per_host(8)
                .pool_idle_timeout(std::time::Duration::from_secs(30))
        };
        let client = provider_client().timeout(config.request_timeout).build()?;
        // reqwest's total deadline also covers the entire response body. Use a
        // separate pool: bound the wait for headers, then each pending read.
        let responses_stream_client = provider_client()
            .connect_timeout(config.request_timeout)
            .read_timeout(config.request_timeout)
            .build()?;
        let official_client = proxy_selection
            .clone()
            .apply(Client::builder())
            .redirect(reqwest::redirect::Policy::none())
            .timeout(config.request_timeout)
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(std::time::Duration::from_secs(30))
            .build()?;
        let legacy_ech = crate::config::EchSettings {
            enabled: config.official_ech_proxy,
            fallback_reason: config.official_ech_fallback_reason.clone(),
        };
        let provider_ech = config
            .providers
            .iter()
            .chain(
                config
                    .default_openai_provider()
                    .filter(|default| !config.providers.iter().any(|p| p.id == default.id)),
            )
            .map(|provider| {
                let settings = config.provider_ech.get(&provider.id).unwrap_or(&legacy_ech);
                (
                    provider.id.clone(),
                    crate::ech::OfficialEch::new(Some(provider.id.clone()), settings.clone()),
                )
            })
            .collect();
        Ok(Self {
            budget: None,
            config,
            client,
            responses_stream_client: Some(responses_stream_client),
            plugin_context: Value::Null,
            plugin_account: None,
            plugin_headers: reqwest::header::HeaderMap::new(),
            official_client,
            official_ech: Arc::new(crate::ech::OfficialEch::new(None, legacy_ech)),
            provider_ech: Arc::new(provider_ech),
            official_direct_client: Arc::new(tokio::sync::OnceCell::new()),
            official_auth_cache: Arc::new(tokio::sync::Mutex::new(None)),
            official_account_auth: Arc::default(),
            subscription_probes: Arc::default(),
            managed_auth_runtimes: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            gzip_support: Arc::default(),
            direct_history: Default::default(),
            responses_websockets: Arc::default(),
            proxy_selection,
            claude_code: Arc::default(),
            agy: Arc::default(),
            agy_workers: Arc::new(tokio::sync::Semaphore::new(agy::MAX_WORKERS)),
            plugins,
        })
    }

    /// Physical sessions keep their existing owner. An account rebind gets a
    /// fresh CLI pool, but the process-local tool bridge and worker limit do
    /// not multiply with the number of still-streaming generations.
    pub(crate) fn inherit_sessions(&mut self, old: &Self) {
        self.agy_workers = old.agy_workers.clone();
        fn claude_owners(config: &GatewayConfig) -> impl Iterator<Item = impl PartialEq + '_> {
            config
                .providers
                .iter()
                .filter(|p| p.enabled && p.preset_id.as_deref() == Some("claude-code"))
                .map(|p| (&p.id, &p.auth, &p.oauth, &p.discovered_credential))
        }
        let known_cli_owners = self
            .config
            .providers
            .iter()
            .filter(|p| p.enabled && p.preset_id.as_deref() == Some("claude-code"))
            .all(|p| {
                !p.auth.api_key.trim().is_empty()
                    && p.oauth.is_none()
                    && p.discovered_credential.is_none()
            });
        self.claude_code =
            if known_cli_owners && claude_owners(&self.config).eq(claude_owners(&old.config)) {
                old.claude_code.clone()
            } else {
                Arc::new(old.claude_code.without_idle_sessions())
            };
        fn agy_owners(config: &GatewayConfig) -> impl Iterator<Item = impl PartialEq + '_> {
            config
                .providers
                .iter()
                .filter(|p| p.enabled && p.preset_id.as_deref() == Some("agy"))
                .map(|p| (&p.id, &p.auth, &p.oauth, &p.discovered_credential))
        }
        self.agy = if agy_owners(&self.config).eq(agy_owners(&old.config)) {
            old.agy.clone()
        } else {
            Arc::new(old.agy.without_idle_sessions())
        };
        // Idle Responses sockets already key endpoint, provider, auth, account,
        // client headers and session. A changed connection policy must reconnect.
        if self.config.official_ech_proxy == old.config.official_ech_proxy
            && self.config.provider_ech == old.config.provider_ech
            && self.config.request_timeout == old.config.request_timeout
        {
            self.responses_websockets = old.responses_websockets.clone();
        }
    }

    pub(crate) async fn send_provider_json(
        &self,
        provider: &ProviderRuntime,
        protocol: ProviderProtocol,
        upstream_model_id: &str,
        hash_key: Option<&str>,
        native_headers: Option<&reqwest::header::HeaderMap>,
        body: Value,
    ) -> Result<reqwest::Response, GatewayError> {
        self.send_provider_json_retaining(
            provider,
            protocol,
            upstream_model_id,
            ProviderRequestMetadata {
                hash_key,
                ..Default::default()
            },
            native_headers,
            body,
        )
        .await
        .map(|(response, _)| response)
    }

    pub(crate) async fn send_provider_json_retaining(
        &self,
        provider: &ProviderRuntime,
        protocol: ProviderProtocol,
        upstream_model_id: &str,
        metadata: ProviderRequestMetadata<'_>,
        native_headers: Option<&reqwest::header::HeaderMap>,
        body: Value,
    ) -> Result<(reqwest::Response, Value), GatewayError> {
        if let Some(plugin_id) = provider.definition().native_plugin_id.as_deref() {
            return self
                .send_native_plugin_json(
                    plugin_id,
                    provider,
                    protocol,
                    upstream_model_id,
                    metadata,
                    body,
                )
                .await;
        }
        let mut url = provider.api_url_for_model(upstream_model_id).into_owned();
        if protocol == ProviderProtocol::GoogleGemini
            && !url.query_pairs().any(|(key, _)| key == "alt")
        {
            url.query_pairs_mut().append_pair("alt", "sse");
        }
        let (target, oauth_headers) = provider
            .provider_http_oauth(&self.client, url.clone(), &body, false)
            .await?;
        let official_headers = if native_headers.is_none() {
            self.official_account_headers(provider, &reqwest::header::HeaderMap::new())
                .await?
        } else {
            None
        };
        let headers = oauth_headers
            .as_ref()
            .or(native_headers)
            .or(official_headers.as_ref());
        let (response, body) = self
            .send_provider_json_once(provider, protocol, metadata, target, headers, body)
            .await?;
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok((response, body));
        }
        let (target, refreshed) = if oauth_headers.is_some() {
            provider
                .provider_http_oauth(&self.client, url, &body, true)
                .await?
        } else {
            (
                url,
                self.refresh_official_account_headers(provider, headers)
                    .await?,
            )
        };
        let Some(refreshed) = refreshed else {
            return Ok((response, body));
        };
        tracing::warn!(
            provider_id = provider.id(),
            "retrying after upstream rejected OAuth credentials"
        );
        self.plugins
            .record_retry(provider.id(), upstream_model_id, response.status().as_u16());
        drop(response);
        self.send_provider_json_once(provider, protocol, metadata, target, Some(&refreshed), body)
            .await
    }

    /// Collected replies retain the ordinary client's absolute deadline.
    pub(crate) fn use_total_response_deadline(&mut self) {
        self.responses_stream_client = None;
    }

    async fn send_provider_json_once(
        &self,
        provider: &ProviderRuntime,
        protocol: ProviderProtocol,
        metadata: ProviderRequestMetadata<'_>,
        url: reqwest::Url,
        headers: Option<&reqwest::header::HeaderMap>,
        body: Value,
    ) -> Result<(reqwest::Response, Value), GatewayError> {
        let custom_sse = protocol == ProviderProtocol::OpenAiResponses
            && body.get("stream").and_then(Value::as_bool) == Some(true)
            && provider.definition().native_plugin_id.is_none()
            && !crate::ech::is_official_url(&url);
        let idle_client = self.responses_stream_client.as_ref().filter(|_| custom_sse);
        let base = if let Some(client) = idle_client {
            client.post(url)
        } else if provider.definition().native_plugin_id.is_some() {
            self.plugin_post(url, provider.id()).await?
        } else {
            self.request(reqwest::Method::POST, url, provider.id())
                .await?
        };
        let base = if self.plugin_headers.is_empty() {
            base
        } else {
            base.headers(self.plugin_headers.clone())
        };
        let authenticated = match headers {
            Some(headers) => base.headers(headers.clone()),
            None => provider.apply_auth_for_protocol(base, protocol),
        };
        let mut request = provider
            .apply_session_affinity(authenticated, metadata.hash_key)
            .header(reqwest::header::ACCEPT, "text/event-stream");
        if provider.definition().is_remote_mixin() {
            // Attribute even stateless requests on the paired host without
            // copying client credentials, originator or turn metadata.
            if let Some(ua) = metadata.user_agent {
                request = request.header(header::USER_AGENT, ua);
            }
            // Preserve the thread's own archive key even when the upstream
            // account follows the parent. Send only opaque IDs.
            if let Some(thread) = metadata.context_key {
                request = request.header("thread-id", thread);
                if let Some(parent) = metadata.hash_key.filter(|parent| *parent != thread) {
                    request = request.header("x-codex-parent-thread-id", parent);
                }
            }
        }
        let sent = self
            .send_json_retaining(request, body, None, metadata.context_key)
            .await;
        if !custom_sse {
            return sent;
        }
        let (mut response, body) = sent?;
        if response.status().is_success() {
            let timeout = if idle_client.is_some() {
                CustomResponsesTimeout::ReadIdle(self.config.request_timeout)
            } else {
                CustomResponsesTimeout::Total(self.config.request_timeout)
            };
            response.extensions_mut().insert(timeout);
        } else if idle_client.is_some()
            && let Some(deadline) = response
                .extensions_mut()
                .remove::<http_compression::JsonErrorDeadline>()
        {
            response = deadline.enforce(response);
        }
        Ok((response, body))
    }

    // Use the same selected proxy policy but never let a redirect move a plugin request
    // (including its body and custom headers) outside its approved origin.
    async fn plugin_post(
        &self,
        url: reqwest::Url,
        provider_id: &str,
    ) -> Result<reqwest::RequestBuilder, GatewayError> {
        if crate::ech::is_official_url(&url) {
            self.official_request(reqwest::Method::POST, url, provider_id)
                .await
        } else {
            Ok(self.official_client.post(url))
        }
    }

    async fn refresh_official_account_headers(
        &self,
        provider: &ProviderRuntime,
        headers: Option<&reqwest::header::HeaderMap>,
    ) -> Result<Option<reqwest::header::HeaderMap>, GatewayError> {
        use crate::provider::auth::official::{
            force_refresh_official_headers, force_refresh_official_headers_for_binding,
        };

        let definition = provider.definition();
        if definition.preset_id.as_deref() != Some("openai") {
            return Ok(None);
        }
        let path = definition
            .oauth_credential_path()
            .context("official account OAuth path is missing")?;
        let auth = if let Some(binding) = &definition.oauth {
            force_refresh_official_headers_for_binding(
                &path,
                &self.official_client,
                binding.account_id.as_deref(),
            )
            .await?
        } else {
            force_refresh_official_headers(&path, &self.official_client).await?
        };
        if let Some((authorization, account_id)) = &auth {
            self.check_named_quota(provider, authorization, account_id.as_ref())
                .await?;
        }
        Ok(auth.map(|(authorization, account_id)| {
            let mut headers = headers.cloned().unwrap_or_default();
            headers.insert(header::AUTHORIZATION, authorization);
            headers.remove("chatgpt-account-id");
            if let Some(account_id) = account_id {
                headers.insert("chatgpt-account-id", account_id);
            }
            headers
        }))
    }

    async fn send_native_plugin_json(
        &self,
        plugin_id: &str,
        provider: &ProviderRuntime,
        protocol: ProviderProtocol,
        upstream_model_id: &str,
        metadata: ProviderRequestMetadata<'_>,
        mut body: Value,
    ) -> Result<(reqwest::Response, Value), GatewayError> {
        let mut default_url = provider.api_url_for_model(upstream_model_id).into_owned();
        if protocol == ProviderProtocol::GoogleGemini
            && !default_url.query_pairs().any(|(key, _)| key == "alt")
        {
            default_url.query_pairs_mut().append_pair("alt", "sse");
        }
        if let Some((root, plugin)) = self.plugins.custom_fetch(plugin_id) {
            let idle = self.responses_stream_client.is_some() && body["stream"] == true;
            let timeout = self.config.request_timeout;
            let mut response = crate::plugin_host::SHARED_SIDECAR_POOL
                .provider_fetch(
                    &root,
                    &plugin,
                    crate::plugin_host::sidecar::FetchRequest {
                        url: &default_url,
                        model: upstream_model_id,
                        body: &body,
                        timeout,
                        idle,
                        context: self.plugin_context.clone(),
                        account: self.plugin_account.as_deref(),
                    },
                )
                .await
                .map_err(|_| GatewayError::Upstream("provider fetch failed".into()))?;
            if protocol == ProviderProtocol::OpenAiResponses {
                response.extensions_mut().insert(if idle {
                    CustomResponsesTimeout::ReadIdle(timeout)
                } else {
                    CustomResponsesTimeout::Total(timeout)
                });
            }
            return Ok((response, body));
        }
        let prepared = self
            .plugins
            .prepare_provider_request_for_account(
                plugin_id,
                provider.id(),
                upstream_model_id,
                default_url.as_str(),
                false,
                self.plugin_account.as_deref(),
            )
            .await?;
        let policy = &provider.definition().request_policy;
        // Only a plugin body patch can change the snapshot used for an auth retry.
        // The common headers-only path continues to move the body without cloning.
        let original = prepared
            .body_patch
            .as_ref()
            .and_then(Value::as_object)
            .filter(|patch| !patch.is_empty())
            .map(|_| body.clone());
        let (mut target_url, headers) =
            resolve_native_plugin_request(&default_url, &prepared, policy, &mut body, || {
                Ok(self.plugins.requires_request_policy(provider.id()))
            })?;
        if protocol == ProviderProtocol::GoogleGemini
            && !target_url.query_pairs().any(|(key, _)| key == "alt")
        {
            target_url.query_pairs_mut().append_pair("alt", "sse");
        }
        if let Some(account) = prepared.account_ref.as_deref() {
            self.plugins
                .validate_account_seat(plugin_id, "provider.prepare_request", account)
                .await?;
        }
        let (response, sent_body) = self
            .send_provider_json_once(
                provider,
                protocol,
                metadata,
                target_url,
                Some(&headers),
                body,
            )
            .await?;
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok((response, sent_body));
        }
        let mut body = original.unwrap_or(sent_body);
        self.plugins
            .record_retry(provider.id(), upstream_model_id, response.status().as_u16());
        let refreshed = self
            .plugins
            .prepare_provider_request_for_account(
                plugin_id,
                provider.id(),
                upstream_model_id,
                default_url.as_str(),
                true,
                prepared
                    .account_ref
                    .as_deref()
                    .or(self.plugin_account.as_deref()),
            )
            .await?;
        drop(response);
        let (mut target_url, headers) =
            resolve_native_plugin_request(&default_url, &refreshed, policy, &mut body, || {
                Ok(self.plugins.requires_request_policy(provider.id()))
            })?;
        if protocol == ProviderProtocol::GoogleGemini
            && !target_url.query_pairs().any(|(key, _)| key == "alt")
        {
            target_url.query_pairs_mut().append_pair("alt", "sse");
        }
        if let Some(account) = refreshed.account_ref.as_deref() {
            self.plugins
                .validate_account_seat(plugin_id, "provider.prepare_request", account)
                .await?;
        }
        self.send_provider_json_once(
            provider,
            protocol,
            metadata,
            target_url,
            Some(&headers),
            body,
        )
        .await
    }

    pub(crate) async fn official_account_headers(
        &self,
        provider: &ProviderRuntime,
        incoming: &reqwest::header::HeaderMap,
    ) -> Result<Option<reqwest::header::HeaderMap>, GatewayError> {
        if provider.definition().preset_id.as_deref() != Some("openai") {
            return Ok(None);
        }
        let definition = provider.definition();
        let path = definition
            .oauth_credential_path()
            .context("official account OAuth path is missing")?;
        let cache = {
            let mut caches = self.official_account_auth.lock().await;
            caches.entry(path.clone()).or_default().clone()
        };
        // A bound instance must still hold the account it was pinned to. Older
        // unbound instances keep the preset's legacy lookup.
        let auth = match definition.oauth.as_ref() {
            Some(binding) => match binding.account_id.as_deref() {
                Some(account_id) => {
                    crate::provider::auth::official::headers_for_account(&path, account_id, &cache)
                        .await
                }
                None => crate::provider::auth::official::headers_unbound(&path, &cache).await,
            },
            None => crate::provider::auth::official::headers(&path, &cache).await,
        };
        let (authorization, account_id) = auth.map_err(GatewayError::Other)?;
        self.check_named_quota(provider, &authorization, account_id.as_ref())
            .await?;
        let mut headers = reqwest::header::HeaderMap::new();
        for &name in FORWARDED_OFFICIAL_HEADERS {
            if let Some(value) = incoming.get(name) {
                headers.insert(
                    reqwest::header::HeaderName::from_static(name),
                    value.clone(),
                );
            }
        }
        headers.insert(header::AUTHORIZATION, authorization);
        if let Some(account_id) = account_id {
            headers.insert("chatgpt-account-id", account_id);
        }
        Ok(Some(headers))
    }

    pub(crate) async fn request(
        &self,
        method: reqwest::Method,
        url: reqwest::Url,
        provider_id: &str,
    ) -> Result<reqwest::RequestBuilder, GatewayError> {
        if crate::ech::is_official_url(&url) {
            return self.official_request(method, url, provider_id).await;
        }
        Ok(self.client.request(method, url))
    }

    fn ech_transport(&self, provider_id: Option<&str>) -> &crate::ech::OfficialEch {
        provider_id
            .and_then(|id| self.provider_ech.get(id))
            .unwrap_or(&self.official_ech)
    }

    async fn official_fallback_client(&self) -> Result<&Client, GatewayError> {
        self.official_direct_client
            .get_or_try_init(|| async {
                // After an ECH failure the official path returns to the ordinary
                // network policy: environment, then system static proxy, then direct.
                crate::platform::proxy::auto_proxy(Client::builder())
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(std::time::Duration::from_secs(10))
                    .timeout(self.config.request_timeout)
                    .pool_max_idle_per_host(4)
                    .pool_idle_timeout(std::time::Duration::from_secs(30))
                    .build()
            })
            .await
            .map_err(GatewayError::Http)
    }

    pub(crate) async fn official_request(
        &self,
        method: reqwest::Method,
        url: reqwest::Url,
        provider_id: &str,
    ) -> Result<reqwest::RequestBuilder, GatewayError> {
        let ech = self.ech_transport(Some(provider_id));
        let official_host = crate::ech::is_official_url(&url);
        if official_host && ech.active() {
            let attempt = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                ech.connection(&url, self.config.request_timeout),
            )
            .await
            .map_err(anyhow::Error::from)
            .and_then(|result| result);
            match attempt {
                Ok(connection) => {
                    return attach_trace(
                        connection.client.request(method, url),
                        OfficialTransport::Ech(connection.transport_id),
                        Some(provider_id),
                    )
                    .map_err(GatewayError::Http);
                }
                Err(error) => ech.disable(error).await.map_err(GatewayError::Other)?,
            }
        }
        let (client, transport) = if official_host && ech.fell_back() {
            (
                self.official_fallback_client().await?,
                OfficialTransport::DirectFallback,
            )
        } else {
            (&self.official_client, OfficialTransport::Default)
        };
        attach_trace(client.request(method, url), transport, Some(provider_id))
            .map_err(GatewayError::Http)
    }

    pub(crate) async fn send_official(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, GatewayError> {
        let (client, request) = request.build_split();
        let (request, trace) = take_trace(request?)?;
        let official = trace.is_some() || crate::ech::is_official_url(request.url());
        let trace =
            trace.or_else(|| official.then(|| TransportTrace::new(OfficialTransport::Untracked)));
        // Only ECH connection failures have a direct retry. Otherwise let
        // the transport release the request bytes as soon as it sends them.
        let uses_ech = trace.as_ref().is_some_and(TransportTrace::uses_ech);
        let retry = if uses_ech { request.try_clone() } else { None };
        if request.method() == reqwest::Method::POST {
            retrier::admit_recovery_post()?;
            self.charge_send(None).await?;
        }
        if crate::provider::tunnel::is_tunnel(request.url().as_str()) {
            // Do not embed the nested WebSocket and TLS handshake state in
            // every ordinary provider future, including recursive fallback paths.
            return Box::pin(crate::provider::tunnel::execute(
                request,
                self.config.request_timeout,
            ))
            .await
            .map_err(GatewayError::Other);
        }
        let result = match &trace {
            Some(trace) => trace.execute(&client, request).await,
            None => client.execute(request).await,
        };
        match result {
            Err(error) if uses_ech && error.is_connect() => {
                let trace = trace
                    .context("ECH request trace is missing")
                    .map_err(GatewayError::Other)?;
                self.ech_transport(trace.provider_id.as_deref())
                    .disable(error.without_url().into())
                    .await
                    .map_err(GatewayError::Other)?;
                if let Some(retry) = retry {
                    let client = self.official_fallback_client().await?;
                    if retry.method() == reqwest::Method::POST {
                        self.charge_send(None).await?;
                    }
                    return trace
                        .direct_retry()
                        .execute(client, retry)
                        .await
                        .map_err(GatewayError::Http);
                }
                Err(GatewayError::Other(anyhow::anyhow!(
                    "ECH connection failed and was disabled; streaming request was not replayed, retry using direct access"
                )))
            }
            other => other.map_err(GatewayError::Http),
        }
    }

    pub(crate) async fn official_tls(
        &self,
        url: &reqwest::Url,
        provider_id: &str,
    ) -> anyhow::Result<Option<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>> {
        let ech = self.ech_transport(Some(provider_id));
        if !crate::ech::is_official_url(url) || !ech.active() {
            return Ok(None);
        }
        let connect = async {
            let connection = ech.connection(url, self.config.request_timeout).await?;
            let host = crate::ech::official_host(url)?;
            let (stream, _) = crate::ech::connect_tls(host, &connection, true).await?;
            Ok::<_, anyhow::Error>(stream)
        };
        match tokio::time::timeout(std::time::Duration::from_secs(20), connect)
            .await
            .map_err(anyhow::Error::from)
            .and_then(|result| result)
        {
            Ok(stream) => Ok(Some(stream)),
            Err(error) => {
                ech.disable(error).await?;
                Ok(None)
            }
        }
    }

    /// Send a provider Anthropic Messages request and return its SSE byte
    /// stream. Refreshes managed auth headers once when the upstream rejects
    /// cached headers with 401.
    pub(crate) async fn send_anthropic_request(
        &self,
        provider: &ProviderRuntime,
        request: crate::anthropic::MessageRequest,
        hash_key: Option<&str>,
        client_beta: Option<&str>,
        native_body: &mut Option<Value>,
    ) -> Result<(AnthropicByteStream, crate::anthropic::MessageRequest), GatewayError> {
        if provider.definition().preset_id.as_deref() == Some("kiro") {
            if native_body.is_some() {
                return Err(GatewayError::BadRequest(
                    "native opaque Messages blocks are unsupported by the Kiro adapter".to_owned(),
                ));
            }
            let stream = self.send_kiro(provider, &request, hash_key).await?;
            return Ok((stream, request));
        }
        let provider_beta = if request.speed.as_deref() == Some("fast") {
            Some(match provider.definition().anthropic_beta.as_deref() {
                Some(configured)
                    if configured
                        .split(',')
                        .any(|item| item.trim() == ANTHROPIC_FAST_BETA) =>
                {
                    configured.to_owned()
                }
                Some(configured) if !configured.trim().is_empty() => {
                    format!("{configured},{ANTHROPIC_FAST_BETA}")
                }
                _ => ANTHROPIC_FAST_BETA.to_owned(),
            })
        } else {
            provider.definition().anthropic_beta.clone()
        };
        let beta = merge_anthropic_beta(provider_beta.as_deref(), client_beta);
        if let Some(plugin_id) = provider.definition().native_plugin_id.as_deref() {
            return self
                .send_native_plugin_anthropic(
                    plugin_id,
                    provider,
                    request,
                    hash_key,
                    beta.as_deref(),
                    native_body,
                )
                .await;
        }
        let (response, request) = self
            .post_anthropic_with_auth_refresh(
                provider,
                request,
                hash_key,
                beta.as_deref(),
                native_body,
            )
            .await?;
        if !response.status().is_success() {
            return Err(body::response_error(
                response,
                format!("provider {} messages endpoint", provider.id()),
            )
            .await?);
        }
        Ok((response.bytes_stream().boxed(), request))
    }

    /// Send Messages with native managed-auth 401 refresh, returning the raw
    /// HTTP response and the retained request on any HTTP status. Callers that
    /// need response headers (e.g. `Retry-After`) or per-attempt inspection use
    /// this without forcing non-2xx responses into `GatewayError` early.
    pub(super) async fn post_anthropic_with_auth_refresh(
        &self,
        provider: &ProviderRuntime,
        mut request: crate::anthropic::MessageRequest,
        hash_key: Option<&str>,
        beta: Option<&str>,
        native_body: &mut Option<Value>,
    ) -> Result<(reqwest::Response, crate::anthropic::MessageRequest), GatewayError> {
        let mut refreshed_native_auth = false;
        loop {
            // The managed auth bridge acts as a header generator. Merge its
            // native headers instead of the stored key.
            let native = self.native_auth_headers(provider).await?;
            // Use the model-level endpoint like the OpenAI protocols so a
            // per-model api_path is honored for Anthropic Messages too.
            let base_request = self
                .request(
                    reqwest::Method::POST,
                    provider.api_url_for_model(&request.model).into_owned(),
                    provider.id(),
                )
                .await?;
            let mut upstream_request = match &native {
                Some(native) => base_request.headers(native.clone()),
                None if provider.aws_sigv4().is_some() => provider
                    .apply_protocol_headers(base_request, ProviderProtocol::AnthropicMessages),
                None => provider.apply_auth(base_request),
            };
            if !self.plugin_headers.is_empty() {
                upstream_request = upstream_request.headers(self.plugin_headers.clone());
            }
            upstream_request = provider.apply_anthropic_beta(upstream_request, beta);
            let upstream_request = provider
                .apply_session_affinity(upstream_request, hash_key)
                .header(header::ACCEPT, "text/event-stream");
            let response = if let Some(body) = native_body.take() {
                let (response, body) = self
                    .send_json_retaining(upstream_request, body, provider.aws_sigv4(), None)
                    .await?;
                *native_body = Some(body);
                response
            } else {
                let (response, retained) = self
                    .send_json_retaining(upstream_request, request, provider.aws_sigv4(), None)
                    .await?;
                request = retained;
                response
            };
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED
                && provider.uses_managed_auth_bridge()
                && !refreshed_native_auth
            {
                tracing::warn!(
                    provider_id = provider.id(),
                    upstream_model_id = %request.model,
                    "refreshing managed authentication after upstream rejected cached headers"
                );
                self.invalidate_native_auth_headers(provider).await?;
                self.plugins
                    .record_retry(provider.id(), &request.model, status.as_u16());
                refreshed_native_auth = true;
                continue;
            }
            return Ok((response, request));
        }
    }

    async fn send_native_plugin_anthropic(
        &self,
        plugin_id: &str,
        provider: &ProviderRuntime,
        request: crate::anthropic::MessageRequest,
        hash_key: Option<&str>,
        beta: Option<&str>,
        native_body: &mut Option<Value>,
    ) -> Result<(AnthropicByteStream, crate::anthropic::MessageRequest), GatewayError> {
        let default_url = provider.api_url_for_model(&request.model).into_owned();
        let base_body = match native_body.take() {
            Some(body) => body,
            None => serde_json::to_value(&request)?,
        };
        if let Some((root, plugin)) = self.plugins.custom_fetch(plugin_id) {
            let response = crate::plugin_host::SHARED_SIDECAR_POOL
                .provider_fetch(
                    &root,
                    &plugin,
                    crate::plugin_host::sidecar::FetchRequest {
                        url: &default_url,
                        model: &request.model,
                        body: &base_body,
                        timeout: self.config.request_timeout,
                        idle: self.responses_stream_client.is_some() && base_body["stream"] == true,
                        context: self.plugin_context.clone(),
                        account: self.plugin_account.as_deref(),
                    },
                )
                .await
                .map_err(|_| GatewayError::Upstream("provider fetch failed".into()))?;
            *native_body = Some(base_body);
            if !response.status().is_success() {
                return Err(body::response_error(response, "plugin messages endpoint").await?);
            }
            return Ok((response.bytes_stream().boxed(), request));
        }
        let mut refreshed = false;
        let mut account = self.plugin_account.clone();
        loop {
            let prepared = self
                .plugins
                .prepare_provider_request_for_account(
                    plugin_id,
                    provider.id(),
                    &request.model,
                    default_url.as_str(),
                    refreshed,
                    account.as_deref(),
                )
                .await?;
            if account.is_none() {
                account = prepared.account_ref.clone();
            }
            let mut outbound = base_body.clone();
            let (target_url, headers) = resolve_native_plugin_request(
                &default_url,
                &prepared,
                &provider.definition().request_policy,
                &mut outbound,
                || Ok(self.plugins.requires_request_policy(provider.id())),
            )?;
            let base_req = self
                .plugin_post(target_url, provider.id())
                .await?
                .headers(self.plugin_headers.clone())
                .headers(headers);
            let upstream_req = provider
                .apply_session_affinity(provider.apply_anthropic_beta(base_req, beta), hash_key)
                .header(header::ACCEPT, "text/event-stream");
            if let Some(account) = prepared.account_ref.as_deref() {
                self.plugins
                    .validate_account_seat(plugin_id, "provider.prepare_request", account)
                    .await?;
            }
            let response = self.send_json(upstream_req, outbound, None).await?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && !refreshed {
                self.plugins
                    .record_retry(provider.id(), &request.model, status.as_u16());
                drop(response);
                refreshed = true;
                continue;
            }
            *native_body = Some(base_body);
            if !status.is_success() {
                return Err(body::response_error(
                    response,
                    format!("provider {} messages endpoint", provider.id()),
                )
                .await?);
            }
            return Ok((response.bytes_stream().boxed(), request));
        }
    }

    /// Send an Anthropic request, retrying a client-style `web_search` tool
    /// call once as a hosted Anthropic server tool.
    pub(crate) async fn anthropic_stream_with_web_search_retry(
        &self,
        provider: &ProviderRuntime,
        mut request: crate::anthropic::MessageRequest,
        hash_key: Option<&str>,
        client_beta: Option<&str>,
        native_body: &mut Option<Value>,
    ) -> Result<AnthropicByteStream, GatewayError> {
        let has_hosted_web_search = request.tools.iter().any(|tool| {
            tool.get("name").and_then(Value::as_str) == Some("web_search")
                && tool
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|tool_type| tool_type.starts_with("web_search_"))
        });
        let client_supplied_user_id = native_body
            .as_ref()
            .and_then(|body| body.pointer("/metadata/user_id"))
            .or_else(|| {
                request
                    .metadata
                    .as_ref()
                    .and_then(|meta| meta.get("user_id"))
            })
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty());
        let gateway_managed_user_id =
            provider.uses_session_affinity() && hash_key.is_some() && !client_supplied_user_id;
        if gateway_managed_user_id && let Some(key) = hash_key {
            set_anthropic_metadata_user_id(&mut request.metadata, native_body.as_mut(), key);
        }
        let (upstream, mut request) = self
            .send_anthropic_with_recovery(provider, request, hash_key, client_beta, native_body)
            .await?;
        if !has_hosted_web_search {
            return Ok(upstream);
        }
        match inspect_anthropic_stream(upstream).await? {
            AnthropicStreamDisposition::Ready(upstream) => Ok(upstream),
            AnthropicStreamDisposition::RetryHostedWebSearch => {
                tracing::warn!(
                    model = %request.model,
                    "retrying client-style web_search call as an Anthropic server tool"
                );
                request.tool_choice = Some(json!({"type":"tool","name":"web_search"}));
                let retry_hash_key = hash_key.map(|_| Uuid::new_v4().to_string());
                if gateway_managed_user_id && let Some(retry_hash_key) = retry_hash_key.as_deref() {
                    set_anthropic_metadata_user_id(
                        &mut request.metadata,
                        native_body.as_mut(),
                        retry_hash_key,
                    );
                }
                if let Some(body) = native_body.as_mut() {
                    body["tool_choice"] = json!({"type":"tool","name":"web_search"});
                }
                retrier::reset_current_recovery_session();
                let (retry, request) = self
                    .send_anthropic_with_recovery(
                        provider,
                        request,
                        retry_hash_key.as_deref().or(hash_key),
                        client_beta,
                        native_body,
                    )
                    .await?;
                match inspect_anthropic_stream(retry).await? {
                    AnthropicStreamDisposition::Ready(retry) => Ok(retry),
                    AnthropicStreamDisposition::RetryHostedWebSearch => {
                        Err(GatewayError::Upstream(format!(
                            "model {} returned a client-style web_search call after a forced hosted-tool retry",
                            request.model
                        )))
                    }
                }
            }
        }
    }
}

/// Write `metadata.user_id` into both the structured Anthropic request and the
/// pre-serialized outbound body (if present) while preserving any other keys in
/// `metadata`.
///
/// Upstreams that convert Anthropic Messages to OpenAI accept only an optional
/// string `metadata.user_id`, and sticky-cache gateways such as Baidu OneAPI
/// require it alongside the affinity header to hit prompt cache.
fn set_anthropic_metadata_user_id(
    request_metadata: &mut Option<Value>,
    native_body: Option<&mut Value>,
    user_id: &str,
) {
    match request_metadata.as_mut().and_then(Value::as_object_mut) {
        Some(meta) => {
            meta.insert("user_id".to_owned(), json!(user_id));
        }
        None => {
            *request_metadata = Some(json!({"user_id": user_id}));
        }
    }
    if let Some(body) = native_body {
        match body.get_mut("metadata").and_then(Value::as_object_mut) {
            Some(meta) => {
                meta.insert("user_id".to_owned(), json!(user_id));
            }
            None => {
                body["metadata"] = json!({"user_id": user_id});
            }
        }
    }
}

/// Merge provider-configured Anthropic betas with the ones the client sent.
///
/// Values keep configuration order, drop blanks and repeats, and stay absent
/// when neither side asked for a beta.
fn merge_anthropic_beta(configured: Option<&str>, client: Option<&str>) -> Option<String> {
    let mut merged: Vec<&str> = Vec::new();
    for value in [configured, client].into_iter().flatten() {
        for item in value.split(',') {
            let item = item.trim();
            if !item.is_empty() && !merged.contains(&item) {
                merged.push(item);
            }
        }
    }
    (!merged.is_empty()).then(|| merged.join(","))
}

async fn inspect_anthropic_stream(
    mut upstream: AnthropicByteStream,
) -> Result<AnthropicStreamDisposition, GatewayError> {
    let mut buffered_chunks = Vec::new();
    let mut decoder = crate::protocol::sse::SseDecoder::default();
    while let Some(chunk) = upstream.next().await {
        let chunk = chunk?;
        let events = decoder.push(&chunk);
        buffered_chunks.push(chunk);
        let mut retry_hosted_web_search = None;
        for event in events {
            if event.data == "[DONE]" {
                retry_hosted_web_search = Some(false);
                break;
            }
            let Ok(payload) = serde_json::from_str::<Value>(&event.data) else {
                continue;
            };
            match payload.get("type").and_then(Value::as_str) {
                Some("content_block_start") => {
                    let block = payload.get("content_block").unwrap_or(&Value::Null);
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool_use") => {
                            retry_hosted_web_search = Some(
                                block.get("name").and_then(Value::as_str) == Some("web_search"),
                            );
                        }
                        Some("server_tool_use") => retry_hosted_web_search = Some(false),
                        _ => {}
                    }
                }
                Some("content_block_delta") => {
                    let delta = payload.get("delta").unwrap_or(&Value::Null);
                    if delta.get("type").and_then(Value::as_str) == Some("text_delta")
                        && delta
                            .get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|text| !text.is_empty())
                    {
                        retry_hosted_web_search = Some(false);
                    }
                }
                Some("message_stop" | "error") => retry_hosted_web_search = Some(false),
                _ => {}
            }
            if retry_hosted_web_search.is_some() {
                break;
            }
        }
        if let Some(retry_hosted_web_search) = retry_hosted_web_search {
            if retry_hosted_web_search {
                return Ok(AnthropicStreamDisposition::RetryHostedWebSearch);
            }
            let prefix = stream::iter(buffered_chunks.into_iter().map(Ok));
            return Ok(AnthropicStreamDisposition::Ready(
                prefix.chain(upstream).boxed(),
            ));
        }
    }
    Ok(AnthropicStreamDisposition::Ready(
        stream::iter(buffered_chunks.into_iter().map(Ok)).boxed(),
    ))
}
