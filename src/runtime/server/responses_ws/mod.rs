use super::auth::check_gateway_auth;
use super::continuation::{Anchor, Turn};
use super::*;
use crate::upstream::transport_log::is_subscription_reserve;
use crate::upstream::websocket::UpstreamWebSocket;
use futures_util::stream::SplitStream;
use std::collections::VecDeque;

mod custom;
mod official;
use custom::{CustomWebSocketState, run_custom_ws_request};
use official::{
    OfficialWebSocketState, official_websocket_request_history, proxy_official_ws_request,
};

type ResponsesClientSender = SplitSink<WebSocket, AxumWsMessage>;
type OfficialWebSocket = (UpstreamWebSocket, ring::digest::Digest);

const MAX_QUEUED_RESPONSES_WS_REQUESTS: usize = 16;

struct ResponsesWsContext<'a> {
    state: &'a mut AppState,
    headers: &'a HeaderMap,
    client_sender: &'a mut ResponsesClientSender,
    official_socket: &'a mut Option<OfficialWebSocket>,
    official_state: &'a mut Option<OfficialWebSocketState>,
    custom_state: &'a mut Option<CustomWebSocketState>,
    anchor: Option<&'a Anchor>,
    official_turn: Option<Turn>,
}

pub(super) async fn responses_ws(
    State(state): State<AppState>,
    headers: HeaderMap,
    anchor: Option<axum::Extension<Anchor>>,
    ws: WebSocketUpgrade,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    Ok(ws
        .max_message_size(super::request_body::MAX_REQUEST_BYTES)
        .max_frame_size(super::request_body::MAX_REQUEST_BYTES)
        .on_upgrade(move |socket| handle_responses_ws(state, headers, socket, anchor.map(|v| v.0)))
        .into_response())
}

async fn handle_responses_ws(
    state: AppState,
    headers: HeaderMap,
    client_socket: WebSocket,
    anchor: Option<Anchor>,
) {
    if let Err(err) = route_responses_ws(state, headers, client_socket, anchor).await {
        tracing::warn!(
            error = %format!("{err:#}"),
            "responses websocket failed"
        );
    }
}

async fn route_responses_ws(
    state: AppState,
    headers: HeaderMap,
    client_socket: WebSocket,
    anchor: Option<Anchor>,
) -> anyhow::Result<()> {
    let (mut client_sender, mut client_receiver) = client_socket.split();
    let mut official_socket = None;
    let mut official_state = None;
    let mut custom_state = None;
    let mut pending_messages = VecDeque::new();

    loop {
        let Some(mut body) = next_responses_ws_body(
            &mut client_sender,
            &mut client_receiver,
            &mut pending_messages,
        )
        .await?
        else {
            return Ok(());
        };
        let _activity = state.activity.begin();
        if body.get("stream").is_none() {
            body["stream"] = Value::Bool(true);
        }
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("<missing>")
            .to_owned();

        // A grant's restored directory belongs to one frame, not the socket.
        let mut frame_state = state.clone();
        let mut context = ResponsesWsContext {
            state: &mut frame_state,
            headers: &headers,
            client_sender: &mut client_sender,
            official_socket: &mut official_socket,
            official_state: &mut official_state,
            custom_state: &mut custom_state,
            anchor: anchor.as_ref(),
            official_turn: None,
        };
        let mut pending_pong = None;
        let result = {
            // Keep listening for a disconnected client during route resolution,
            // the upstream handshake, and every response frame, regardless of
            // which transport the selected model uses.
            let request = handle_responses_ws_request(&mut context, body, &model);
            tokio::pin!(request);
            loop {
                tokio::select! {
                    biased;
                    incoming = client_receiver.next() => {
                        match incoming {
                            Some(Ok(message @ (AxumWsMessage::Text(_) | AxumWsMessage::Binary(_)))) => {
                                if !queue_responses_ws_message(&mut pending_messages, message) {
                                    break None;
                                }
                            }
                            Some(Ok(AxumWsMessage::Ping(bytes))) => {
                                pending_pong = Some(bytes);
                            }
                            Some(Ok(AxumWsMessage::Pong(_))) => {}
                            Some(Ok(AxumWsMessage::Close(_))) | None => break None,
                            Some(Err(error)) => return Err(error.into()),
                        }
                    }
                    result = &mut request => break Some(result),
                }
            }
        };
        // Returning drops any official connection and its replay history,
        // including a reused socket whose current request was just cancelled.
        let Some(result) = result else {
            return Ok(());
        };
        result?;
        if let Some(bytes) = pending_pong {
            client_sender.send(AxumWsMessage::Pong(bytes)).await?;
        }
    }
}

fn queue_responses_ws_message(
    pending: &mut VecDeque<AxumWsMessage>,
    message: AxumWsMessage,
) -> bool {
    fn message_bytes(message: &AxumWsMessage) -> usize {
        match message {
            AxumWsMessage::Text(text) => text.len(),
            AxumWsMessage::Binary(bytes) => bytes.len(),
            _ => 0,
        }
    }
    let pending_bytes = pending.iter().map(message_bytes).sum::<usize>();
    if pending.len() >= MAX_QUEUED_RESPONSES_WS_REQUESTS
        || pending_bytes.saturating_add(message_bytes(&message))
            > super::request_body::MAX_REQUEST_BYTES
    {
        return false;
    }
    pending.push_back(message);
    true
}

async fn handle_responses_ws_request(
    context: &mut ResponsesWsContext<'_>,
    mut body: Value,
    model: &str,
) -> anyhow::Result<()> {
    if let Some(anchor) = context.anchor {
        let owner = anchor.owner.clone();
        let active = tokio::task::spawn_blocking(move || {
            crate::config::devices::history::active_key(&owner)
        })
        .await??;
        if !active {
            send_responses_ws_failure(
                context.client_sender,
                None,
                None,
                "gateway key revoked",
                "invalid_request_error",
            )
            .await?;
            return Ok(());
        }
        // On the same socket retain native continuation, tool inventory and
        // route checks. A fresh socket may only use this exact grant's record.
        let live = body["previous_response_id"].as_str().is_some_and(|id| {
            context
                .custom_state
                .as_ref()
                .is_some_and(|s| s.response_id == id)
                || context
                    .official_state
                    .as_ref()
                    .is_some_and(|s| s.response_id == id)
        });
        let lite = crate::upstream::uses_responses_lite(
            &crate::upstream::responses_lite_frame_headers(context.headers, &body),
        );
        if !live {
            match anchor.restore(&mut body, model, lite).await {
                Ok(catalog) => context.state.bind_grant_catalog(catalog),
                Err(error) => {
                    send_responses_ws_failure(
                        context.client_sender,
                        None,
                        None,
                        error,
                        "invalid_request_error",
                    )
                    .await?;
                    return Ok(());
                }
            }
        }
    }
    if let Ok(route) = context
        .state
        .gateway
        .resolve_responses_route(model, context.headers, &body)
        .await
        && let Some((endpoint, upstream_model_id)) = route.native_responses()
        && !context.state.gateway.plan_required(&body, &route)
    {
        body["model"] = Value::String(upstream_model_id.to_owned());
        return handle_official_ws_request(context, endpoint, body, (upstream_model_id, model))
            .await;
    }
    handle_custom_ws_request(context, body, model).await
}

async fn handle_official_ws_request(
    context: &mut ResponsesWsContext<'_>,
    endpoint: &crate::upstream::BoundResponsesEndpoint,
    body: Value,
    models: (&str, &str),
) -> anyhow::Result<()> {
    let (upstream_model_id, downstream_model) = models;
    let body = crate::gateway::prepare_compaction_replay(body, true).await?;
    let body = crate::upstream::normalize_official_responses_body(body)?;
    let (mut body, _) = crate::images::normalize_provider_images_blocking(body).await?;
    *context.custom_state = None;
    let routing = crate::gateway::stable_session_routing(context.headers, &body)?;
    let session = routing
        .as_ref()
        .filter(|routing| !routing.derived)
        .map(|routing| routing.context_hash_key.as_str());
    if context
        .official_state
        .as_ref()
        .is_some_and(|state| state.endpoint != *endpoint || state.session.as_deref() != session)
    {
        *context.official_state = None;
        *context.official_socket = None;
    }
    tracing::debug!(
        model = downstream_model,
        route = "official_ws",
        "routing responses websocket request"
    );
    let mut request_history =
        match official_websocket_request_history(&body, context.official_state.take()) {
            Ok(history) => history,
            Err(error) => {
                *context.official_socket = None;
                *context.official_state = None;
                send_responses_ws_failure(
                    context.client_sender,
                    None,
                    None,
                    error,
                    "invalid_request_error",
                )
                .await?;
                return Ok(());
            }
        };
    context.official_turn = context.anchor.and_then(|anchor| {
        let input = request_history
            .as_ref()
            .map(|s| s.history.as_slice())
            .or_else(|| body["input"].as_array().map(Vec::as_slice));
        input.map(|items| anchor.socket_turn(downstream_model, items))
    });
    let mut real_request;
    let observation = {
        if let Some(continuation) = request_history.as_mut() {
            let original_input = std::mem::replace(
                &mut body["input"],
                Value::Array(std::mem::take(&mut continuation.history)),
            );
            let previous_response_id = body
                .as_object_mut()
                .and_then(|request| request.remove("previous_response_id"));
            real_request = context.state.gateway.warmup.note_official(
                &body,
                upstream_model_id,
                downstream_model,
                context.headers,
            );
            let observation = context.state.gateway.official_prefix_observation(
                endpoint,
                upstream_model_id,
                context.headers,
                &body,
            );
            let Value::Array(history) = body["input"].take() else {
                unreachable!("official cache observation input was not an array");
            };
            continuation.history = history;
            body["input"] = original_input;
            if let Some(previous_response_id) = previous_response_id {
                body["previous_response_id"] = previous_response_id;
            }
            observation?
        } else {
            real_request = context.state.gateway.warmup.note_official(
                &body,
                upstream_model_id,
                downstream_model,
                context.headers,
            );
            context.state.gateway.official_prefix_observation(
                endpoint,
                upstream_model_id,
                context.headers,
                &body,
            )?
        }
    };
    let mut usage_observer =
        observation.map(crate::gateway::UpstreamCacheObserver::new_requiring_terminal_delivery);
    let request_error = proxy_official_ws_request(
        context,
        endpoint,
        routing,
        &mut body,
        models,
        &mut request_history,
        &mut usage_observer,
    )
    .await?;
    if context.official_state.is_some()
        && let Some(guard) = &mut real_request
    {
        guard.complete();
    }
    if let Some((error, response_id)) = request_error {
        *context.official_state = None;
        tracing::warn!(
            model = downstream_model,
            error = %error,
            "official responses websocket request failed"
        );
        send_responses_ws_failure(
            context.client_sender,
            response_id,
            None,
            &error,
            request_error_code(&error, "server_error"),
        )
        .await?;
    }
    Ok(())
}

async fn handle_custom_ws_request(
    context: &mut ResponsesWsContext<'_>,
    mut body: Value,
    model: &str,
) -> anyhow::Result<()> {
    disconnect_official_ws_for_custom_request(context, model);
    tracing::debug!(
        model,
        route = "custom_ws",
        "routing responses websocket request"
    );
    let next_state: anyhow::Result<_> = async {
        let session = crate::gateway::stable_session_routing(context.headers, &body)?
            .filter(|routing| !routing.derived)
            .map(|routing| routing.context_hash_key);
        if context
            .custom_state
            .as_ref()
            .is_some_and(|state| state.session != session)
        {
            *context.custom_state = None;
        }
        let mut state = run_custom_ws_request(context, &mut body).await?;
        if let Some(state) = &mut state {
            state.session = session;
        }
        Ok(state)
    }
    .await;
    match next_state {
        Ok(state) => *context.custom_state = state,
        Err(error) => {
            *context.custom_state = None;
            tracing::warn!(
                model,
                error = %format!("{error:#}"),
                "custom responses websocket request failed"
            );
            send_responses_ws_failure(
                context.client_sender,
                None,
                None,
                crate::error::client_message(error.as_ref()),
                request_error_code(&error, "invalid_request_error"),
            )
            .await?;
        }
    }
    Ok(())
}

fn disconnect_official_ws_for_custom_request(context: &mut ResponsesWsContext<'_>, model: &str) {
    if context.official_socket.take().is_some() {
        tracing::debug!(
            model,
            "closing official websocket before custom model request"
        );
    }
    *context.official_state = None;
}

fn request_error_code(error: &anyhow::Error, fallback: &'static str) -> &'static str {
    if error.downcast_ref().is_some_and(is_subscription_reserve) {
        "insufficient_quota"
    } else {
        fallback
    }
}

async fn send_responses_ws_failure(
    client_sender: &mut ResponsesClientSender,
    response_id: Option<String>,
    model: Option<&str>,
    error: impl std::fmt::Display,
    code: &str,
) -> anyhow::Result<()> {
    client_sender
        .send(AxumWsMessage::Text(
            crate::protocol::sse::response_failed_payload(
                response_id,
                model,
                if code == "insufficient_quota" {
                    crate::upstream::subscription::reserve_message()
                } else {
                    error.to_string()
                },
                code,
            )
            .to_string()
            .into(),
        ))
        .await?;
    Ok(())
}

fn take_custom_request_input(body: &mut Value) -> anyhow::Result<Vec<Value>> {
    match body
        .as_object_mut()
        .and_then(|request| request.remove("input"))
    {
        Some(Value::Array(input)) => Ok(input),
        _ => anyhow::bail!("custom request input must be an array"),
    }
}

async fn next_responses_ws_body(
    client_sender: &mut SplitSink<WebSocket, AxumWsMessage>,
    client_receiver: &mut SplitStream<WebSocket>,
    pending_messages: &mut VecDeque<AxumWsMessage>,
) -> anyhow::Result<Option<Value>> {
    if let Some(message) = pending_messages.pop_front() {
        return responses_ws_body(&message).map(Some);
    }
    loop {
        match client_receiver.next().await {
            Some(Ok(message @ (AxumWsMessage::Text(_) | AxumWsMessage::Binary(_)))) => {
                return Ok(Some(responses_ws_body(&message)?));
            }
            Some(Ok(AxumWsMessage::Ping(bytes))) => {
                client_sender.send(AxumWsMessage::Pong(bytes)).await?;
            }
            Some(Ok(AxumWsMessage::Pong(_))) => {}
            Some(Ok(AxumWsMessage::Close(_))) | None => return Ok(None),
            Some(Err(err)) => return Err(err.into()),
        }
    }
}

fn responses_ws_body(message: &AxumWsMessage) -> anyhow::Result<Value> {
    match message {
        AxumWsMessage::Text(text) => Ok(serde_json::from_str(text)?),
        AxumWsMessage::Binary(bytes) => Ok(serde_json::from_slice(bytes)?),
        other => {
            anyhow::bail!("responses websocket frame must be JSON text or binary, got {other:?}")
        }
    }
}
