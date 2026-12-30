use anyhow::Context;
use axum::http::header;
use axum::http::{HeaderMap, HeaderValue};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use serde_json::Value;

use super::UpstreamAccess;
use crate::error::GatewayError;
use crate::protocol::convert::is_gateway_thinking;
use crate::provider::{SESSION_HEADER, SESSION_HEADER_ALIAS};

pub(super) const RESPONSES_LITE_HEADER: &str = "x-openai-internal-codex-responses-lite";
pub(super) const WS_RESPONSES_LITE: &str =
    "ws_request_header_x_openai_internal_codex_responses_lite";

pub(crate) fn uses_responses_lite(headers: &HeaderMap) -> bool {
    headers
        .get(RESPONSES_LITE_HEADER)
        .is_some_and(|value| value == "true")
}

/// Codex negotiates Lite per response.create, not once for the socket.
/// A planned turn can travel over HTTP; translate only this boolean flag.
pub(crate) fn responses_lite_frame_headers<'a>(
    headers: &'a HeaderMap,
    body: &Value,
) -> std::borrow::Cow<'a, HeaderMap> {
    let flag = match body["client_metadata"][WS_RESPONSES_LITE].as_str() {
        Some("true") => true,
        Some("false") => false,
        _ => return std::borrow::Cow::Borrowed(headers),
    };
    if uses_responses_lite(headers) == flag {
        return std::borrow::Cow::Borrowed(headers);
    }
    let mut headers = headers.clone();
    if flag {
        headers.insert(RESPONSES_LITE_HEADER, HeaderValue::from_static("true"));
    } else {
        headers.remove(RESPONSES_LITE_HEADER);
    }
    std::borrow::Cow::Owned(headers)
}

/// Headers the official backend understands from the Codex client. Kept at
/// the transport boundary; the server forwards them verbatim.
pub(crate) const FORWARDED_OFFICIAL_HEADERS: &[&str] = &[
    "openai-beta",
    "x-codex-installation-id",
    "x-codex-beta-features",
    "originator",
    "x-codex-originator",
    "x-openai-subagent",
    "x-openai-memgen-request",
    "x-codex-turn-state",
    "x-codex-turn-metadata",
    "x-codex-parent-thread-id",
    "x-oai-attestation",
    "x-responsesapi-include-timing-metrics",
    RESPONSES_LITE_HEADER,
    "openai-organization",
    "openai-project",
    "user-agent",
    "accept-language",
    SESSION_HEADER,
    "x-session-id",
    "thread-id",
    "x-client-request-id",
    "x-request-id",
    "x-codex-window-id",
];

pub(crate) use crate::provider::auth::official::CachedOfficialAuth;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BoundResponsesEndpoint {
    pub(crate) provider_id: String,
    pub(crate) url: reqwest::Url,
    account_id: Option<String>,
    auth_path: std::path::PathBuf,
}

pub(crate) fn forward_official_headers(
    mut request: reqwest::RequestBuilder,
    headers: &HeaderMap,
) -> reqwest::RequestBuilder {
    for &name in FORWARDED_OFFICIAL_HEADERS {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    request
}

pub(crate) enum SavedPromptCacheKey {
    Unchanged,
    Inserted,
    Replaced(Value),
}

impl SavedPromptCacheKey {
    pub(crate) fn restore(self, body: &mut Value) {
        if let Some(object) = body.as_object_mut() {
            match self {
                Self::Unchanged => {}
                Self::Replaced(value) => {
                    object.insert("prompt_cache_key".to_owned(), value);
                }
                Self::Inserted => {
                    object.remove("prompt_cache_key");
                }
            }
        }
    }
}

/// Canonicalize the session header. Only paired requests need the device-scoped
/// cache key on the wire. Keep local request bodies unchanged.
pub(crate) fn prepare_official_session_affinity<'a>(
    headers: &'a HeaderMap,
    body: &mut Value,
    session_key: Option<&str>,
) -> (std::borrow::Cow<'a, HeaderMap>, SavedPromptCacheKey) {
    let scope_to_session = headers.contains_key(crate::gateway_access::DEVICE_HEADER);
    let existing_session = headers
        .get(SESSION_HEADER)
        .filter(|value| !value.is_empty());
    let desired_header = if scope_to_session {
        session_key.and_then(|key| HeaderValue::from_str(key).ok())
    } else if existing_session.is_none() {
        headers
            .get(SESSION_HEADER_ALIAS)
            .filter(|value| !value.is_empty())
            .cloned()
            .or_else(|| session_key.and_then(|key| HeaderValue::from_str(key).ok()))
    } else {
        None
    };
    let headers = if let Some(value) = desired_header
        && existing_session != Some(&value)
    {
        // Preserve caller identity for socket isolation, never for forwarding.
        let mut selected = HeaderMap::new();
        for name in FORWARDED_OFFICIAL_HEADERS
            .iter()
            .copied()
            .chain(super::responses_websocket::SOCKET_IDENTITY_HEADERS)
        {
            if let Some(value) = headers.get(name) {
                selected.insert(name, value.clone());
            }
        }
        selected.insert(SESSION_HEADER, value);
        std::borrow::Cow::Owned(selected)
    } else {
        std::borrow::Cow::Borrowed(headers)
    };

    let saved = if scope_to_session
        && let Some(key) = session_key
        && let Some(object) = body.as_object_mut()
        && object.get("prompt_cache_key").and_then(Value::as_str) != Some(key)
    {
        object
            .insert("prompt_cache_key".to_owned(), Value::String(key.to_owned()))
            .map_or(SavedPromptCacheKey::Inserted, SavedPromptCacheKey::Replaced)
    } else {
        SavedPromptCacheKey::Unchanged
    };

    (headers, saved)
}

impl UpstreamAccess {
    /// Read the bound default ChatGPT account's auth pair.
    ///
    /// Outbound official traffic follows the instance that owns the default
    /// account: its credential path and pinned account, never the inbound
    /// compatibility path. The account check makes a swapped credential file a
    /// re-authorization request instead of silently spending another account's
    /// quota.
    pub(crate) fn default_responses_endpoint(&self) -> anyhow::Result<BoundResponsesEndpoint> {
        let provider = self
            .config
            .default_openai_provider()
            .context("the default ChatGPT account is not configured")?;
        let path = self
            .config
            .default_openai_auth_path
            .as_deref()
            .context("the default ChatGPT account credential path is missing")?;
        // Persisted startup always uses the Codex endpoint. A caller building
        // GatewayConfig directly can supply a local protocol fixture.
        let url = reqwest::Url::parse(&self.config.official_responses_url)?;
        Self::bind_responses_endpoint(provider, url, path)
    }

    pub(crate) fn provider_responses_endpoint(
        &self,
        provider: &crate::provider::ProviderRuntime,
    ) -> anyhow::Result<BoundResponsesEndpoint> {
        if self
            .config
            .default_openai_provider()
            .is_some_and(|default| default.id == provider.id())
        {
            return self.default_responses_endpoint();
        }
        let path = provider
            .definition()
            .oauth_credential_path()
            .context("the ChatGPT account credential path is missing")?;
        Self::bind_responses_endpoint(provider.definition(), provider.api_url().clone(), &path)
    }

    fn bind_responses_endpoint(
        provider: &crate::provider::ProviderDefinition,
        url: reqwest::Url,
        path: &std::path::Path,
    ) -> anyhow::Result<BoundResponsesEndpoint> {
        anyhow::ensure!(
            provider.enabled,
            "the ChatGPT account provider {} is disabled",
            provider.id
        );
        let binding = provider
            .oauth
            .as_ref()
            .context("the ChatGPT account has no credential binding")?;
        let loopback = match url.host() {
            Some(url::Host::Ipv4(address)) => address.is_loopback(),
            Some(url::Host::Ipv6(address)) => address.is_loopback(),
            Some(url::Host::Domain(domain)) => domain == "localhost",
            None => false,
        };
        anyhow::ensure!(
            (url.scheme() == "https"
                && url.host_str() == Some("chatgpt.com")
                && url.port_or_known_default() == Some(443)
                && url.path() == "/backend-api/codex/responses")
                || (url.scheme() == "http" && loopback && url.path().ends_with("/responses")),
            "invalid endpoint for the bound Codex Responses account"
        );
        anyhow::ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "Codex Responses endpoint must not include credentials, queries, or fragments"
        );
        Ok(BoundResponsesEndpoint {
            provider_id: provider.id.clone(),
            url,
            account_id: binding.account_id.clone(),
            auth_path: path.to_owned(),
        })
    }

    pub(crate) async fn bound_responses_auth(
        &self,
        endpoint: &BoundResponsesEndpoint,
        refresh: bool,
    ) -> anyhow::Result<(HeaderValue, Option<HeaderValue>)> {
        if refresh {
            return crate::provider::auth::official::force_refresh_official_headers_for_binding(
                &endpoint.auth_path,
                &self.official_client,
                endpoint.account_id.as_deref(),
            )
            .await?
            .context("the bound account does not support token refresh");
        }
        let cache = {
            let mut caches = self.official_account_auth.lock().await;
            caches
                .entry(endpoint.auth_path.clone())
                .or_default()
                .clone()
        };
        match endpoint.account_id.as_deref() {
            Some(account_id) => {
                crate::provider::auth::official::headers_for_account(
                    &endpoint.auth_path,
                    account_id,
                    &cache,
                )
                .await
            }
            None => {
                crate::provider::auth::official::headers_unbound(&endpoint.auth_path, &cache).await
            }
        }
    }

    /// Bind the quota read to the exact credentials used for this send.
    /// Inbound auth and local model resolution never check spending limits.
    pub(crate) async fn checked_responses_auth(
        &self,
        endpoint: &BoundResponsesEndpoint,
    ) -> Result<crate::provider::auth::official::OfficialAuthHeaders, GatewayError> {
        let auth = self.bound_responses_auth(endpoint, false).await?;
        self.check_codex_quota(
            &endpoint.provider_id,
            &endpoint.url,
            &auth.0,
            auth.1.as_ref(),
        )
        .await?;
        Ok(auth)
    }

    pub(super) async fn check_named_quota(
        &self,
        provider: &crate::provider::ProviderRuntime,
        authorization: &HeaderValue,
        account_id: Option<&HeaderValue>,
    ) -> Result<(), GatewayError> {
        // Unlike a bound endpoint, a named provider can have a custom URL.
        // Only send the extra OAuth quota request to the ChatGPT origin.
        let url = provider.api_url();
        if url.scheme() == "https"
            && url.host_str() == Some("chatgpt.com")
            && url.port_or_known_default() == Some(443)
        {
            self.check_codex_quota(provider.id(), url, authorization, account_id)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn check_codex_quota(
        &self,
        provider_id: &str,
        endpoint: &reqwest::Url,
        authorization: &HeaderValue,
        account_id: Option<&HeaderValue>,
    ) -> Result<ring::digest::Digest, GatewayError> {
        // The quota cache and a reused WebSocket must agree on both the
        // selected workspace and the login that authorized the request.
        let mut identity = ring::digest::Context::new(&ring::digest::SHA256);
        if let Some(account) = account_id {
            identity.update(account.as_bytes());
        }
        identity.update(&[0]);
        identity.update(authorization.as_bytes());
        let owner = identity.finish();
        // The wham usage endpoint belongs to the Codex backend only.
        // Generic /v1/responses endpoints have no such quota contract.
        if endpoint.path() != "/backend-api/codex/responses" {
            return Ok(owner);
        }
        self.check_subscription(provider_id, owner, None, async {
            let url = endpoint.join("/backend-api/wham/usage")?;
            let mut request = self
                .official_request(reqwest::Method::GET, url, provider_id)
                .await?
                .header(header::AUTHORIZATION, authorization)
                .header("originator", "codex_cli_rs");
            if let Some(account) = account_id {
                request = request.header("chatgpt-account-id", account);
            }
            let response = self.send_official(request).await?;
            crate::provider::codex_subscription_windows(response).await
        })
        .await?;
        Ok(owner)
    }

    /// Read the inbound Codex CLI login used to authenticate loopback clients.
    ///
    /// Reads `codex_auth_path` directly (never redirected to Mixin's own
    /// `oauth/official.json`), so a Codex account switch or token refresh on
    /// disk is never shadowed by a separate Mixin login. Returns `(headers,
    /// from_cache)` so callers only bypass cache when a cached entry mismatched.
    pub(crate) async fn official_inbound_auth_cached(
        &self,
        bypass_cache: bool,
    ) -> anyhow::Result<((HeaderValue, Option<HeaderValue>), bool)> {
        crate::provider::auth::official::headers_at_cached(
            &self.config.codex_auth_path,
            &self.official_auth_cache,
            bypass_cache,
        )
        .await
    }

    /// Send an official Responses request with auth and forwarded client
    /// headers. Callers map status and wrap the byte stream.
    ///
    /// Use the same plaintext tool contract as custom Responses providers.
    /// Opaque native messages remain opaque, including on upstream failures.
    pub(crate) async fn send_official_responses(
        &self,
        endpoint: &BoundResponsesEndpoint,
        headers: &HeaderMap,
        mut body: Value,
        prefer_websocket: bool,
    ) -> Result<(reqwest::Response, Value, bool), GatewayError> {
        let saved = crate::protocol::convert::collaboration::prepare_request(&mut body, None)?;
        let plaintext_collaboration = saved.active();
        let wire_ids = crate::protocol::call_ids::Projection::apply(&mut body, None);
        let body = OfficialResponsesBody::new(body)?;
        let (response, body) = self
            .send_official_body(endpoint, headers, body, prefer_websocket)
            .await?;
        let mut body = body.0;
        wire_ids.restore(&mut body);
        crate::protocol::convert::collaboration::restore_request(&mut body, saved);
        Ok((response, body, plaintext_collaboration))
    }

    async fn send_official_body(
        &self,
        endpoint: &BoundResponsesEndpoint,
        headers: &HeaderMap,
        body: OfficialResponsesBody,
        prefer_websocket: bool,
    ) -> Result<(reqwest::Response, OfficialResponsesBody), GatewayError> {
        let (authorization, account_id) = self.checked_responses_auth(endpoint).await?;
        let url = endpoint.url.clone();
        // A first-frame WebSocket rejection has not delivered any events.
        // Give a 401 the same one-shot OAuth recovery as an HTTP rejection.
        let (response, body) = if prefer_websocket
            // Approved plugin headers belong to this attempt, not a reusable
            // handshake. Only the HTTP sender applies them to each request.
            && self.plugin_headers.is_empty()
            && url.path() == "/backend-api/codex/responses"
            && body.0.get("stream").and_then(Value::as_bool) == Some(true)
            && body.0.get("previous_response_id").is_none()
            && body.0.get("input").is_some_and(Value::is_array)
            && let Some(response) = self
                .try_official_responses_websocket(
                    url.clone(),
                    &endpoint.provider_id,
                    headers,
                    (&authorization, account_id.as_ref()),
                    serde_json::to_value(&body)
                        .map_err(|error| GatewayError::Other(error.into()))?,
                )
                .await?
        {
            (response, body)
        } else {
            let request = self
                .official_responses_request(endpoint, headers, authorization, account_id)
                .await?;
            self.send_json_retaining(request, body, None, None).await?
        };
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok((response, body));
        }
        let refreshed =
            crate::provider::auth::official::force_refresh_official_headers_for_binding(
                &endpoint.auth_path,
                &self.official_client,
                endpoint.account_id.as_deref(),
            )
            .await?;
        let Some((authorization, account_id)) = refreshed else {
            return Ok((response, body));
        };
        self.check_codex_quota(
            &endpoint.provider_id,
            &endpoint.url,
            &authorization,
            account_id.as_ref(),
        )
        .await?;
        tracing::warn!(
            provider_id = endpoint.provider_id,
            "retrying after upstream rejected OAuth credentials"
        );
        if let Some(model) = body.0["model"].as_str() {
            self.plugins
                .record_retry(&endpoint.provider_id, model, response.status().as_u16());
        }
        drop(response);
        let request = self
            .official_responses_request(endpoint, headers, authorization, account_id)
            .await?;
        self.send_json_retaining(request, body, None, None).await
    }

    async fn official_responses_request(
        &self,
        endpoint: &BoundResponsesEndpoint,
        headers: &HeaderMap,
        authorization: HeaderValue,
        account_id: Option<HeaderValue>,
    ) -> Result<reqwest::RequestBuilder, GatewayError> {
        let mut request = self
            .official_request(
                reqwest::Method::POST,
                endpoint.url.clone(),
                &endpoint.provider_id,
            )
            .await?
            .header(header::AUTHORIZATION, authorization)
            .header(header::ACCEPT, "text/event-stream");
        if let Some(account_id) = account_id {
            request = request.header("chatgpt-account-id", account_id);
        }
        Ok(forward_official_headers(
            request.headers(self.plugin_headers.clone()),
            headers,
        ))
    }
}

struct OfficialResponsesBody(Value);

// ChatGPT's Codex backend requires stateless Responses requests.
const OFFICIAL_RESPONSES_STORE: bool = false;

impl OfficialResponsesBody {
    fn new(mut body: Value) -> Result<Self, GatewayError> {
        if let Some(object) = body.as_object_mut() {
            if object.contains_key("top_k") {
                return Err(GatewayError::BadRequest("the official Responses API does not support topK; disable topK or choose a provider that supports it".to_owned()));
            }
            if let Some(input) = object.get_mut("input").and_then(Value::as_array_mut) {
                for item in input {
                    if !is_foreign_reasoning(item) {
                        validate_agent_message_content(item)?;
                        restore_custom_tool_call_id(item);
                    }
                }
            }
        }
        Ok(Self(body))
    }
}

impl Serialize for OfficialResponsesBody {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let Some(object) = self.0.as_object() else {
            return self.0.serialize(serializer);
        };
        let mut output = serializer.serialize_map(None)?;
        output.serialize_entry("store", &OFFICIAL_RESPONSES_STORE)?;
        for (key, value) in object {
            if matches!(
                key.as_str(),
                "__mixin_gemini_generation_config" | "max_output_tokens" | "store"
            ) {
                continue;
            }
            if key == "input"
                && let Some(input) = value.as_array()
            {
                output.serialize_entry(key, &OfficialResponsesInput(input))?;
            } else {
                output.serialize_entry(key, value)?;
            }
        }
        output.end()
    }
}

struct OfficialResponsesInput<'a>(&'a [Value]);

impl Serialize for OfficialResponsesInput<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut output = serializer.serialize_seq(None)?;
        for item in self.0 {
            if !is_foreign_reasoning(item) {
                output.serialize_element(item)?;
            }
        }
        output.end()
    }
}

pub(crate) fn normalize_official_responses_body(body: Value) -> Result<Value, GatewayError> {
    let OfficialResponsesBody(mut body) = OfficialResponsesBody::new(body)?;
    if let Some(object) = body.as_object_mut() {
        object.insert("store".to_owned(), Value::Bool(OFFICIAL_RESPONSES_STORE));
        object.remove("__mixin_gemini_generation_config");
        object.remove("max_output_tokens");
        if let Some(input) = object.get_mut("input").and_then(Value::as_array_mut) {
            input.retain(|item| !is_foreign_reasoning(item));
        }
    }
    Ok(body)
}

/// Provider routes carry freeform tool calls as function calls, so a replayed
/// `custom_tool_call` can hold the upstream's `fc_` id. The official endpoint
/// requires the `ctc_` prefix for this item type.
fn restore_custom_tool_call_id(item: &mut Value) {
    if item.get("type").and_then(Value::as_str) != Some("custom_tool_call") {
        return;
    }
    let Some(id) = item.get("id").and_then(Value::as_str) else {
        return;
    };
    if id.starts_with("ctc_") {
        return;
    }
    let suffix = id.strip_prefix("fc_").unwrap_or(id);
    item["id"] = Value::String(format!("ctc_{suffix}"));
}

fn validate_agent_message_content(item: &Value) -> Result<(), GatewayError> {
    if item.get("type").and_then(Value::as_str) != Some("agent_message") {
        return Ok(());
    }
    let content = item
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| GatewayError::BadRequest("agent_message missing content".to_owned()))?;
    for part in content {
        // The official endpoint owns this envelope. Validate its shape, but
        // never infer encryption from the payload or turn it into user text.
        if part.get("type").and_then(Value::as_str) != Some("encrypted_content") {
            continue;
        }
        part.get("encrypted_content")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                GatewayError::BadRequest(
                    "agent_message encrypted_content missing payload".to_owned(),
                )
            })?;
    }
    Ok(())
}

fn is_foreign_reasoning(item: &Value) -> bool {
    if item.get("type").and_then(Value::as_str) != Some("reasoning") {
        return false;
    }
    let has_content = match item.get("content") {
        Some(Value::Array(content)) => !content.is_empty(),
        Some(Value::String(content)) => !content.is_empty(),
        Some(Value::Object(content)) => !content.is_empty(),
        Some(Value::Bool(_) | Value::Number(_)) => true,
        Some(Value::Null) | None => false,
    };
    has_content
        || item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(is_gateway_thinking)
}
