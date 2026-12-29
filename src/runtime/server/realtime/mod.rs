use super::auth::check_gateway_auth;
use super::*;
use crate::provider::ProviderProtocol;
use crate::upstream::{BoundResponsesEndpoint, forward_official_headers};
use std::time::{Duration, Instant};

mod routing;
mod transport;

use routing::{
    RealtimeRoute, provider_realtime_url, resolve_realtime_route, rewrite_custom_call_location,
    set_mapped_query, set_official_call_query,
};

const REALTIME_CALL_BODY_LIMIT: usize = 4 * 1024 * 1024;
const MAX_NATIVE_CALLS: usize = 128;
const NATIVE_CALL_TTL: Duration = Duration::from_secs(60 * 60);

pub(super) struct NativeRealtimeCall {
    id: String,
    credential: Option<ring::digest::Digest>,
    session: Option<String>,
    endpoint: BoundResponsesEndpoint,
    expires_at: Instant,
}

fn realtime_client_scope(
    headers: &HeaderMap,
) -> Result<(Option<ring::digest::Digest>, Option<String>), GatewayError> {
    let credential = crate::gateway_access::bearer_token(headers)
        .map(|token| ring::digest::digest(&ring::digest::SHA256, token.as_bytes()));
    let session = super::auth::stable_session_routing(headers, &Value::Null)?
        .filter(|routing| !routing.derived)
        .map(|routing| routing.session_id);
    Ok((credential, session))
}

pub(super) async fn realtime_ws(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, GatewayError> {
    transport::proxy_realtime_ws(state, uri, headers, ws, None).await
}

pub(super) async fn live_ws(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, GatewayError> {
    transport::proxy_realtime_ws(state, uri, headers, ws, None).await
}

pub(super) async fn live_sideband_ws(
    State(state): State<AppState>,
    Path(call_id): Path<String>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, GatewayError> {
    transport::proxy_realtime_ws(state, uri, headers, ws, Some(call_id)).await
}

pub(super) async fn realtime_call(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| GatewayError::BadRequest("missing Content-Type".to_owned()))?;
    let boundary = multipart_boundary(content_type)?;
    let body = axum::body::to_bytes(body, REALTIME_CALL_BODY_LIMIT)
        .await
        .map_err(|error| {
            GatewayError::BadRequest(format!("invalid realtime call body: {error}"))
        })?;
    let sdp = multipart_text_field(&body, &boundary, "sdp")?;
    let session = multipart_text_field(&body, &boundary, "session")?;
    let mut session = serde_json::from_str::<Value>(&session).map_err(|error| {
        GatewayError::BadRequest(format!("invalid realtime call session JSON: {error}"))
    })?;
    let requested_model = session.get("model").and_then(Value::as_str);
    let route = resolve_realtime_route(&state, requested_model).await?;
    let is_live = uri.path() == "/v1/live";
    let (upstream, provider_id, native_endpoint) = match route {
        RealtimeRoute::Native {
            endpoint,
            upstream_model_id,
        } => {
            if let Some(model) = upstream_model_id {
                session["model"] = Value::String(model);
            }
            let mut url = endpoint
                .url
                .join("realtime/calls")
                .map_err(|error| GatewayError::Other(error.into()))?;
            set_official_call_query(&mut url, uri.query(), is_live);
            let (authorization, account_id) = state
                .upstream
                .bound_responses_auth(&endpoint, false)
                .await
                .map_err(GatewayError::Other)?;
            let mut request = state
                .upstream
                .official_request(reqwest::Method::POST, url, &endpoint.provider_id)
                .await?
                .header(header::AUTHORIZATION, authorization);
            if let Some(account_id) = account_id {
                request = request.header("chatgpt-account-id", account_id);
            }
            let request = forward_official_headers(request, &headers)
                .json(&json!({"sdp": sdp, "session": session}));
            let upstream = state.upstream.send_official(request).await?;
            (upstream, None, Some(endpoint))
        }
        RealtimeRoute::Provider {
            provider,
            upstream_model_id,
        } => {
            let upstream_model_id = upstream_model_id.ok_or_else(|| {
                GatewayError::BadRequest("custom realtime call is missing a model".to_owned())
            })?;
            session["model"] = Value::String(upstream_model_id.to_owned());
            let mut url =
                provider_realtime_url(provider, Some(upstream_model_id), is_live, true, None)?;
            set_mapped_query(&mut url, uri.query(), None, None)?;
            let multipart = encode_realtime_multipart(&boundary, &sdp, &session);
            let request = forward_official_headers(
                provider.apply_auth_for_protocol(
                    state
                        .upstream
                        .request(reqwest::Method::POST, url, provider.id())
                        .await?,
                    ProviderProtocol::OpenAiResponses,
                ),
                &headers,
            )
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(multipart);
            (
                state.upstream.send_official(request).await?,
                Some(provider.id()),
                None,
            )
        }
    };
    let status = upstream.status();
    let content_type = upstream.headers().get(header::CONTENT_TYPE).cloned();
    let location = upstream
        .headers()
        .get(header::LOCATION)
        .map(|location| rewrite_custom_call_location(location, provider_id, is_live))
        .transpose()?;
    let body = upstream.bytes().await?;
    if !status.is_success() {
        return Err(GatewayError::Upstream(format!(
            "realtime call endpoint returned {status}: {}",
            String::from_utf8_lossy(&body)
        )));
    }
    if let Some(endpoint) = native_endpoint
        && let Some(id) = location
            .as_ref()
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split('?').next())
            .and_then(|path| path.trim_end_matches('/').rsplit('/').next())
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            })
    {
        let (credential, session) = realtime_client_scope(&headers)?;
        let mut calls = state.realtime_calls.lock().await;
        let now = Instant::now();
        calls.retain(|call| call.expires_at > now && call.id != id);
        if calls.len() == MAX_NATIVE_CALLS {
            calls.pop_front();
        }
        calls.push_back(NativeRealtimeCall {
            id: id.to_owned(),
            credential,
            session,
            endpoint: *endpoint,
            expires_at: now + NATIVE_CALL_TTL,
        });
    }
    let mut response = Response::builder().status(status);
    if let Some(content_type) = content_type {
        response = response.header(header::CONTENT_TYPE, content_type);
    }
    if let Some(location) = location {
        response = response.header(header::LOCATION, location);
    }
    response
        .body(Body::from(body))
        .map_err(|error| GatewayError::Other(error.into()))
}

fn encode_realtime_multipart(boundary: &str, sdp: &str, session: &Value) -> String {
    format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"sdp\"\r\nContent-Type: application/sdp\r\n\r\n{sdp}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"session\"\r\nContent-Type: application/json\r\n\r\n{session}\r\n--{boundary}--\r\n"
    )
}

fn multipart_boundary(content_type: &str) -> Result<String, GatewayError> {
    if !content_type
        .split(';')
        .next()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("multipart/form-data"))
    {
        return Err(GatewayError::BadRequest(
            "realtime call Content-Type must be multipart/form-data".to_owned(),
        ));
    }
    content_type
        .split(';')
        .skip(1)
        .find_map(|parameter| {
            let (name, value) = parameter.trim().split_once('=')?;
            name.eq_ignore_ascii_case("boundary")
                .then(|| value.trim().trim_matches('"').to_owned())
        })
        .filter(|boundary| !boundary.is_empty())
        .ok_or_else(|| GatewayError::BadRequest("missing multipart boundary".to_owned()))
}

fn multipart_text_field(
    body: &[u8],
    boundary: &str,
    field_name: &str,
) -> Result<String, GatewayError> {
    let body = std::str::from_utf8(body).map_err(|error| {
        GatewayError::BadRequest(format!(
            "realtime call multipart body is not UTF-8: {error}"
        ))
    })?;
    let marker = format!("--{boundary}");
    for part in body.split(&marker) {
        let Some((headers, value)) = part.split_once("\r\n\r\n") else {
            continue;
        };
        let expected_name = format!("name=\"{field_name}\"");
        if headers.lines().any(|line| {
            line.to_ascii_lowercase()
                .starts_with("content-disposition:")
                && line.contains(&expected_name)
        }) {
            return Ok(value.strip_suffix("\r\n").unwrap_or(value).to_owned());
        }
    }
    Err(GatewayError::BadRequest(format!(
        "missing realtime call multipart field: {field_name}"
    )))
}
