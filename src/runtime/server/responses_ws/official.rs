use axum::extract::ws::Message as AxumWsMessage;
use axum::http::{HeaderMap, header};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use memchr::memmem;
use serde_json::{Value, json};
use tokio_tungstenite_proxy::tungstenite::Message as TungsteniteMessage;
use tokio_tungstenite_proxy::tungstenite::client::IntoClientRequest;

use super::super::AppState;
use super::{OfficialWebSocket, ResponsesWsContext, take_custom_request_input};
use crate::protocol::convert::collaboration::{self, NAMESPACE as COLLABORATION_NAMESPACE};
use crate::provider::auth::official::OfficialAuthHeaders;
use crate::upstream::websocket::connect_official_websocket;
use crate::upstream::{BoundResponsesEndpoint, FORWARDED_OFFICIAL_HEADERS};

#[derive(Debug)]
struct OfficialWebSocketRequestError {
    source: anyhow::Error,
    response_started: bool,
    response_id: Option<String>,
}

#[derive(Debug)]
pub(super) struct OfficialWebSocketState {
    pub(super) endpoint: BoundResponsesEndpoint,
    pub(super) session: Option<String>,
    pub(super) response_id: String,
    model: String,
    pub(super) history: Vec<Value>,
    plaintext_collaboration: bool,
    collaboration_tool: Option<Value>,
}

enum OfficialWebSocketResponse {
    Refreshed(OfficialAuthHeaders),
    Completed {
        response_id: String,
        items_added: Vec<Value>,
    },
    Failed,
    ClientWriteFailed(axum::Error),
}

pub(super) async fn proxy_official_ws_request(
    context: &mut ResponsesWsContext<'_>,
    endpoint: &BoundResponsesEndpoint,
    routing: Option<crate::gateway::UpstreamRouting>,
    body: &mut Value,
    models: (&str, &str),
    request_history: &mut Option<OfficialWebSocketState>,
    usage_observer: &mut Option<crate::gateway::UpstreamCacheObserver>,
) -> anyhow::Result<Option<(anyhow::Error, Option<String>)>> {
    let (model, downstream_model) = models;
    let (affinity_headers, _) = crate::upstream::prepare_official_session_affinity(
        context.headers,
        body,
        routing.as_ref().map(|route| route.hash_key.as_str()),
    );
    let mut retry_available = true;
    // A persistent socket can outlive several quota windows. Check every
    // response.create, including turns that need no new handshake.
    let mut refreshed = None;
    loop {
        if let Err(error) = connect_and_expand_official_request(
            context.state,
            endpoint,
            &affinity_headers,
            context.official_socket,
            body,
            request_history,
            refreshed.take(),
        )
        .await
        {
            *context.official_socket = None;
            if retry_available
                && !error
                    .downcast_ref()
                    .is_some_and(super::is_subscription_reserve)
            {
                retry_available = false;
                tracing::warn!(model, error = %error, "retrying official responses websocket connection");
                continue;
            }
            return Ok(Some((error, None)));
        }
        if request_history.as_ref().is_some_and(|previous| {
            crate::protocol::call_ids::delta_needs_full_input(body, &previous.history)
        }) && let Some(previous) = request_history.take()
        {
            expand_official_request(body, previous);
        }
        let inherited_tools = request_history
            .as_ref()
            .filter(|previous| previous.plaintext_collaboration)
            .map(|previous| {
                (
                    previous.history.as_slice(),
                    previous.collaboration_tool.as_ref(),
                )
            });
        let saved = collaboration::prepare_request(body, inherited_tools)?;
        let plaintext_collaboration = saved.active();
        let wire_ids = crate::protocol::call_ids::Projection::apply(
            body,
            request_history
                .as_ref()
                .map(|state| state.history.as_slice()),
        );
        let result = proxy_official_responses_ws(
            context,
            retry_available.then_some(endpoint),
            body,
            usage_observer.as_mut(),
            plaintext_collaboration,
            downstream_model,
        )
        .await;
        wire_ids.restore(body);
        collaboration::restore_request(body, saved);
        match result {
            Ok(OfficialWebSocketResponse::Refreshed(auth)) => {
                refreshed = Some(auth);
                retry_available = false;
                *context.official_socket = None;
                context
                    .state
                    .gateway
                    .plugins
                    .record_retry(&endpoint.provider_id, model, 401);
            }
            Ok(OfficialWebSocketResponse::Completed {
                response_id,
                items_added,
            }) => {
                let (mut history, previous_tool) = match request_history.take() {
                    Some(previous) => (previous.history, previous.collaboration_tool),
                    None => (take_custom_request_input(body)?, None),
                };
                history.extend(items_added);
                let collaboration_tool = body["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|tool| {
                        tool["type"] == "namespace" && tool["name"] == COLLABORATION_NAMESPACE
                    })
                    .cloned()
                    .or(previous_tool);
                *context.official_state = Some(OfficialWebSocketState {
                    endpoint: endpoint.clone(),
                    session: routing
                        .filter(|route| !route.derived)
                        .map(|route| route.context_hash_key),
                    response_id,
                    model: model.to_owned(),
                    history,
                    plaintext_collaboration,
                    collaboration_tool,
                });
                return Ok(None);
            }
            Ok(OfficialWebSocketResponse::Failed) => {
                *context.official_socket = None;
                *context.official_state = None;
                return Ok(None);
            }
            Ok(OfficialWebSocketResponse::ClientWriteFailed(error)) => {
                return Err(error.into());
            }
            Err(error) if !error.response_started && retry_available => {
                retry_available = false;
                *context.official_socket = None;
                tracing::warn!(
                    model,
                    error = %error.source,
                    "retrying official responses websocket before any response started"
                );
            }
            Err(error) => {
                *context.official_socket = None;
                return Ok(Some((error.source, error.response_id)));
            }
        }
    }
}

async fn connect_and_expand_official_request(
    state: &AppState,
    endpoint: &BoundResponsesEndpoint,
    headers: &HeaderMap,
    official_socket: &mut Option<OfficialWebSocket>,
    body: &mut Value,
    request_history: &mut Option<OfficialWebSocketState>,
    refreshed: Option<OfficialAuthHeaders>,
) -> anyhow::Result<()> {
    let auth = match refreshed {
        Some(auth) => auth,
        None => state.upstream.bound_responses_auth(endpoint, false).await?,
    };
    let owner = state
        .upstream
        .check_codex_quota(
            &endpoint.provider_id,
            &endpoint.url,
            &auth.0,
            auth.1.as_ref(),
        )
        .await?;
    if official_socket
        .as_ref()
        .is_some_and(|(_, previous)| previous.as_ref() == owner.as_ref())
    {
        return Ok(());
    }
    *official_socket = None;
    let socket = connect_official_responses_ws(state, endpoint, headers, auth).await?;
    *official_socket = Some((socket, owner));
    if let Some(previous) = request_history.take() {
        expand_official_request(body, previous);
    }
    Ok(())
}

fn expand_official_request(body: &mut Value, previous: OfficialWebSocketState) {
    body["input"] = Value::Array(previous.history);
    if let Some(fields) = body.as_object_mut() {
        fields.remove("previous_response_id");
    }
    // A full replay must include the original top-level declaration as well as dynamic history.
    if let Some(tool) = previous.collaboration_tool {
        if body["tools"].is_null() {
            body["tools"] = json!([]);
        }
        if let Some(tools) = body["tools"].as_array_mut()
            && !tools
                .iter()
                .any(|tool| tool["type"] == "namespace" && tool["name"] == COLLABORATION_NAMESPACE)
        {
            tools.push(tool);
        }
    }
}

async fn connect_official_responses_ws(
    state: &AppState,
    endpoint: &BoundResponsesEndpoint,
    headers: &HeaderMap,
    (authorization, account_id): OfficialAuthHeaders,
) -> anyhow::Result<super::UpstreamWebSocket> {
    let websocket_url = websocket_url_from_http_url(endpoint.url.as_str())?;
    let mut request = websocket_url.into_client_request()?;
    {
        let request_headers = request.headers_mut();
        request_headers.insert(header::AUTHORIZATION, authorization);
        if let Some(account_id) = account_id {
            request_headers.insert("chatgpt-account-id", account_id);
        }
        for &name in FORWARDED_OFFICIAL_HEADERS {
            if let Some(value) = headers.get(name) {
                request_headers.insert(name, value.clone());
            }
        }
    }
    let official_socket = tokio::time::timeout(
        state.config.request_timeout,
        connect_official_websocket(
            request,
            &state.upstream,
            state.websocket_proxy_env(),
            &endpoint.provider_id,
        ),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "official websocket connect timed out after {:?}",
            state.config.request_timeout
        )
    })??;
    Ok(official_socket)
}

fn official_client_message(
    message: TungsteniteMessage,
    error: Option<Value>,
    response_id: &Option<String>,
    downstream_model: &str,
) -> Result<AxumWsMessage, std::str::Utf8Error> {
    if let Some(error) = error {
        let failure = crate::protocol::sse::response_failed_payload_with_error(
            response_id.clone(),
            Some(downstream_model),
            error,
        );
        return Ok(AxumWsMessage::Text(failure.to_string().into()));
    }
    // Axum and the proxy use different UTF-8 wrappers over the same Bytes.
    Ok(if let TungsteniteMessage::Text(text) = message {
        AxumWsMessage::Text(Bytes::from(text).try_into()?)
    } else {
        AxumWsMessage::Binary(message.into_data())
    })
}

async fn proxy_official_responses_ws(
    context: &mut ResponsesWsContext<'_>,
    retry_endpoint: Option<&BoundResponsesEndpoint>,
    body: &Value,
    mut usage_observer: Option<&mut crate::gateway::UpstreamCacheObserver>,
    plaintext_collaboration: bool,
    downstream_model: &str,
) -> Result<OfficialWebSocketResponse, OfficialWebSocketRequestError> {
    let idle_timeout = context.state.config.request_timeout;
    let (official_socket, _) =
        context
            .official_socket
            .as_mut()
            .ok_or_else(|| OfficialWebSocketRequestError {
                source: anyhow::anyhow!("official websocket is not connected"),
                response_started: false,
                response_id: None,
            })?;
    tokio::time::timeout(
        idle_timeout,
        official_socket.send(TungsteniteMessage::Text(body.to_string().into())),
    )
    .await
    .map_err(|_| OfficialWebSocketRequestError {
        source: anyhow::anyhow!(
            "idle timeout sending official websocket request after {idle_timeout:?}"
        ),
        response_started: false,
        response_id: None,
    })?
    .map_err(|err| OfficialWebSocketRequestError {
        source: err.into(),
        response_started: false,
        response_id: None,
    })?;
    let mut response_started = false;
    let mut response_id = None;
    let mut items_added = Vec::new();
    let remap_model = body["model"].as_str() != Some(downstream_model);
    loop {
        let mut message = tokio::time::timeout(idle_timeout, official_socket.next())
            .await
            .map_err(|_| OfficialWebSocketRequestError {
                source: anyhow::anyhow!(
                    "idle timeout waiting for official websocket after {idle_timeout:?}"
                ),
                response_started,
                response_id: response_id.clone(),
            })?
            .ok_or_else(|| OfficialWebSocketRequestError {
                source: anyhow::anyhow!(
                    "official responses websocket ended before a terminal response"
                ),
                response_started,
                response_id: response_id.clone(),
            })?
            .map_err(|err| OfficialWebSocketRequestError {
                source: err.into(),
                response_started,
                response_id: response_id.clone(),
            })?;
        let mut event = match &message {
            TungsteniteMessage::Text(text) => {
                parse_official_ws_event(text.as_bytes(), response_id.as_deref())
            }
            TungsteniteMessage::Binary(bytes) => {
                parse_official_ws_event(bytes, response_id.as_deref())
            }
            _ => None,
        };
        // An explicit first-frame rejection is safe to replay once. Never
        // refresh after forwarding a frame, or hide an unrecoverable 401.
        if !response_started
            && let Some(endpoint) = retry_endpoint
            && event
                .as_ref()
                .is_some_and(|v| v["type"] == "error" && v["status"] == 401)
        {
            match context
                .state
                .upstream
                .bound_responses_auth(endpoint, true)
                .await
            {
                Ok(auth) => return Ok(OfficialWebSocketResponse::Refreshed(auth)),
                Err(_) => {
                    tracing::warn!(provider_id = %endpoint.provider_id, "official websocket OAuth recovery unavailable")
                }
            }
        }
        if plaintext_collaboration && let Some(event) = event.as_mut() {
            collaboration::restore_event(event).map_err(|error| {
                OfficialWebSocketRequestError {
                    source: error.into(),
                    // A protocol rejection must never replay executable calls.
                    response_started: true,
                    response_id: response_id.clone(),
                }
            })?;
        }
        if let Some(event) = event.as_ref()
            && let Some(observer) = usage_observer.as_deref_mut()
        {
            observer.observe_value(event);
        }
        if let Some(event) = event.as_mut() {
            let mut rewrite = plaintext_collaboration;
            if remap_model && let Some(model) = event.pointer_mut("/response/model") {
                *model = Value::String(downstream_model.to_owned());
                rewrite = true;
            }
            if rewrite {
                message = TungsteniteMessage::Text(event.to_string().into());
            }
        }
        if response_id.is_none() {
            response_id = event
                .as_ref()
                .and_then(|event| event.pointer("/response/id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        let terminal_type = event
            .as_ref()
            .and_then(|event| event.get("type"))
            .and_then(Value::as_str)
            .filter(|event_type| {
                matches!(
                    *event_type,
                    "response.completed" | "response.failed" | "response.incomplete" | "error"
                )
            })
            .map(str::to_owned);
        match message {
            TungsteniteMessage::Ping(bytes) => {
                tokio::time::timeout(
                    idle_timeout,
                    official_socket.send(TungsteniteMessage::Pong(bytes)),
                )
                .await
                .map_err(|_| OfficialWebSocketRequestError {
                    source: anyhow::anyhow!(
                        "idle timeout sending official websocket pong after {idle_timeout:?}"
                    ),
                    response_started,
                    response_id: response_id.clone(),
                })?
                .map_err(|err| OfficialWebSocketRequestError {
                    source: err.into(),
                    response_started,
                    response_id: response_id.clone(),
                })?;
            }
            TungsteniteMessage::Pong(_) | TungsteniteMessage::Frame(_) => {}
            TungsteniteMessage::Close(_) => {
                return Err(OfficialWebSocketRequestError {
                    source: anyhow::anyhow!(
                        "official responses websocket closed before a terminal response"
                    ),
                    response_started,
                    response_id,
                });
            }
            message @ (TungsteniteMessage::Text(_) | TungsteniteMessage::Binary(_)) => {
                let error = (terminal_type.as_deref() == Some("error"))
                    .then(|| official_websocket_error(event.as_ref()));
                let client_message =
                    official_client_message(message, error, &response_id, downstream_model)
                        .map_err(|err| OfficialWebSocketRequestError {
                            source: err.into(),
                            response_started,
                            response_id: response_id.clone(),
                        })?;
                // Only move the item once the complete wire frame owns its bytes.
                if let Some(event) = event.as_mut()
                    && event.get("type").and_then(Value::as_str)
                        == Some("response.output_item.done")
                {
                    let item =
                        event
                            .get_mut("item")
                            .ok_or_else(|| OfficialWebSocketRequestError {
                                source: anyhow::anyhow!(
                                    "official output_item.done event is missing item"
                                ),
                                response_started,
                                response_id: response_id.clone(),
                            })?;
                    items_added.push(item.take());
                }
                if terminal_type.as_deref() == Some("response.completed") {
                    super::Turn::record_socket(
                        context.official_turn.take(),
                        event.as_ref().and_then(|v| v.get("response")),
                        &items_added,
                    )
                    .await;
                }
                response_started = true;
                if let Err(error) = context.client_sender.send(client_message).await {
                    return Ok(OfficialWebSocketResponse::ClientWriteFailed(error));
                }
            }
        }
        if let Some(terminal_type) = terminal_type {
            if let Some(observer) = usage_observer.as_deref_mut() {
                observer.terminal_delivered();
            }
            if terminal_type != "response.completed" {
                return Ok(OfficialWebSocketResponse::Failed);
            }
            let response = event
                .as_ref()
                .and_then(|event| event.get("response"))
                .ok_or_else(|| OfficialWebSocketRequestError {
                    source: anyhow::anyhow!("official completed response is missing response"),
                    response_started,
                    response_id: response_id.clone(),
                })?;
            let completed_response_id = response
                .get("id")
                .and_then(Value::as_str)
                .filter(|response_id| !response_id.is_empty())
                .ok_or_else(|| OfficialWebSocketRequestError {
                    source: anyhow::anyhow!("official completed response is missing id"),
                    response_started,
                    response_id: response_id.clone(),
                })?
                .to_owned();
            // A terminal-only upstream must leave the same prefix on this
            // socket that a fresh HTTP or WS continuation will restore.
            let items_added = response["output"]
                .as_array()
                .filter(|_| items_added.is_empty())
                .cloned()
                .unwrap_or(items_added);
            return Ok(OfficialWebSocketResponse::Completed {
                response_id: completed_response_id,
                items_added,
            });
        }
    }
}

fn official_websocket_error(event: Option<&Value>) -> Value {
    match event.and_then(|event| event.get("error")) {
        Some(error @ Value::Object(_)) => error.clone(),
        Some(Value::String(message)) => json!({"message": message, "type": "server_error"}),
        _ => json!({
            "message": event
                .and_then(|event| event.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("official responses websocket request failed"),
            "type": "server_error"
        }),
    }
}

fn parse_official_ws_event(bytes: &[u8], response_id: Option<&str>) -> Option<Value> {
    if response_id.is_some()
        && memmem::find(bytes, b"response.output_text.delta").is_none()
        && memmem::find(bytes, b"response.reasoning_summary_text.delta").is_none()
        && memmem::find(bytes, b"response.output_item.done").is_none()
        && memmem::find(bytes, b"response.output_item.added").is_none()
        && memmem::find(bytes, b"response.completed").is_none()
        && memmem::find(bytes, b"response.failed").is_none()
        && memmem::find(bytes, b"response.incomplete").is_none()
        && memmem::find(bytes, b"\"type\": \"error\"").is_none()
        && memmem::find(bytes, b"\"type\":\"error\"").is_none()
    {
        return None;
    }
    serde_json::from_slice::<Value>(bytes).ok()
}

pub(super) fn official_websocket_request_history(
    body: &Value,
    state: Option<OfficialWebSocketState>,
) -> anyhow::Result<Option<OfficialWebSocketState>> {
    let incremental_input = body
        .get("input")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("official request input must be an array"))?;
    let Some(previous_response_id) = body.get("previous_response_id").and_then(Value::as_str)
    else {
        return Ok(None);
    };
    let mut state = state.ok_or_else(|| {
        anyhow::anyhow!("unknown official previous_response_id: {previous_response_id}")
    })?;
    if previous_response_id != state.response_id {
        anyhow::bail!("unknown official previous_response_id: {previous_response_id}");
    }
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("official request is missing model"))?;
    if model != state.model {
        anyhow::bail!(
            "official previous_response_id belongs to model {}",
            state.model
        );
    }
    state.history.extend(incremental_input.iter().cloned());
    Ok(Some(state))
}

fn websocket_url_from_http_url(url: &str) -> anyhow::Result<String> {
    if let Some(rest) = url.strip_prefix("https://") {
        return Ok(format!("wss://{rest}"));
    }
    if let Some(rest) = url.strip_prefix("http://") {
        return Ok(format!("ws://{rest}"));
    }
    anyhow::bail!("official responses URL must start with http:// or https://")
}
