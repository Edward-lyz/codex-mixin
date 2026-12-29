use super::auth::check_gateway_auth;
use super::*;
use crate::upstream::forward_official_headers;

pub(super) async fn image_generations(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let routed_prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .map(|prompt| state.image_routes.resolve_prompt(prompt))
        .transpose()
        .map_err(GatewayError::BadRequest)?
        .flatten();
    if let Some(route) = routed_prompt {
        body["prompt"] = Value::String(route.clean_prompt);
        let provider_id = route.provider_id.ok_or_else(|| {
            GatewayError::BadRequest(
                "routed image request is missing its provider identity".to_owned(),
            )
        })?;
        let provider = state
            .providers
            .provider(&provider_id)
            .filter(|provider| provider.definition().enabled)
            .ok_or_else(|| {
                GatewayError::BadRequest(format!(
                    "routed image request provider {provider_id} is unavailable"
                ))
            })?;
        let url = provider
            .image_generation_url()
            .ok_or_else(|| {
                GatewayError::Other(anyhow::anyhow!(
                    "routed image request provider {provider_id} has no image generation endpoint"
                ))
            })?
            .clone();
        let request = provider_image_request(&state, provider, url).await?;
        let upstream = state.upstream.send_json(request, body, None).await?;
        return proxy_image_response(upstream, &format!("provider {provider_id}")).await;
    }

    if let Some(provider) = state.providers.auxiliary_image_provider() {
        let url = provider
            .image_generation_url()
            .expect("checked above")
            .clone();
        let request = provider_image_request(&state, provider, url).await?;
        let upstream = state.upstream.send_json(request, body, None).await?;
        return proxy_image_response(upstream, &format!("provider {}", provider.id())).await;
    }

    if state.providers.has_enabled_auxiliary_model_upstream() {
        return Err(GatewayError::Other(anyhow::anyhow!(
            "enabled auxiliary provider has no image generation endpoint"
        )));
    }

    forward_native_image_request(&state, &headers, body, "images/generations").await
}

async fn provider_image_request(
    state: &AppState,
    provider: &ProviderRuntime,
    url: reqwest::Url,
) -> Result<reqwest::RequestBuilder, GatewayError> {
    let request = state
        .upstream
        .request(reqwest::Method::POST, url, provider.id())
        .await?
        .header(header::ACCEPT, "application/json");
    if let Some(headers) = state
        .upstream
        .official_account_headers(provider, &HeaderMap::new())
        .await?
    {
        return Ok(request.headers(headers));
    }
    match state.upstream.native_auth_headers(provider).await? {
        Some(native) => Ok(request.headers(native)),
        None => Ok(provider.apply_auth(request)),
    }
}

pub(super) async fn image_edits(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    if body
        .get("prompt")
        .and_then(Value::as_str)
        .map(|prompt| state.image_routes.resolve_prompt(prompt))
        .transpose()
        .map_err(GatewayError::BadRequest)?
        .flatten()
        .is_some()
    {
        return Err(GatewayError::BadRequest(
            "custom upstream image editing is not supported".to_owned(),
        ));
    }
    forward_native_image_request(&state, &headers, body, "images/edits").await
}

async fn forward_native_image_request(
    state: &AppState,
    headers: &HeaderMap,
    body: Value,
    path: &str,
) -> Result<Response, GatewayError> {
    let endpoint = state
        .upstream
        .default_responses_endpoint()
        .map_err(GatewayError::Other)?;
    let url = endpoint
        .url
        .join(path)
        .map_err(|error| GatewayError::Other(error.into()))?;
    let (authorization, account_id) = state
        .upstream
        .bound_responses_auth(&endpoint, false)
        .await
        .map_err(GatewayError::Other)?;
    let mut request = state
        .upstream
        .official_request(reqwest::Method::POST, url, &endpoint.provider_id)
        .await?
        .header(header::AUTHORIZATION, authorization)
        .header(header::ACCEPT, "application/json");
    if let Some(account_id) = account_id {
        request = request.header("chatgpt-account-id", account_id);
    }
    let request = forward_official_headers(request, headers);
    let upstream = state.upstream.send_json(request, body, None).await?;
    proxy_image_response(upstream, &format!("provider {}", endpoint.provider_id)).await
}

async fn proxy_image_response(
    upstream: reqwest::Response,
    endpoint: &str,
) -> Result<Response, GatewayError> {
    let status = upstream.status();
    let content_type = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json")
        .to_owned();
    if !status.is_success() {
        let body = upstream.text().await?;
        return Err(GatewayError::Upstream(format!(
            "{endpoint} image endpoint returned {status}: {body}"
        )));
    }
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from_stream(upstream.bytes_stream()))
        .map_err(|err| GatewayError::Other(err.into()))
}
