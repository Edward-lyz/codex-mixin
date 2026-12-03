use super::auth::check_gateway_auth;
use super::*;
use futures_util::stream::SplitStream;
use std::collections::VecDeque;

mod custom;
mod official;
use custom::{CustomWebSocketState, run_custom_ws_request};
use official::{
    OfficialWebSocketState, official_websocket_request_history, proxy_official_ws_request,
};

type OfficialWebSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
type ResponsesClientSender = SplitSink<WebSocket, AxumWsMessage>;

const MAX_QUEUED_RESPONSES_WS_REQUESTS: usize = 16;

struct ResponsesWsContext<'a> {
    state: &'a AppState,
    headers: &'a HeaderMap,
    client_sender: &'a mut ResponsesClientSender,
    official_socket: &'a mut Option<OfficialWebSocket>,
    official_state: &'a mut Option<OfficialWebSocketState>,
    custom_state: &'a mut Option<CustomWebSocketState>,
}

pub(super) async fn responses_ws(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    Ok(ws
        .max_message_size(super::request_body::MAX_REQUEST_BYTES)
        .max_frame_size(super::request_body::MAX_REQUEST_BYTES)
        .on_upgrade(move |socket| handle_responses_ws(state, headers, socket))
        .into_response())
}

async fn handle_responses_ws(state: AppState, headers: HeaderMap, client_socket: WebSocket) {
    if let Err(err) = route_responses_ws(state, headers, client_socket).await {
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
) -> anyhow::Result<()> {
    let (mut client_sender, mut client_receiver) = client_socket.split();
    let mut official_socket = None;
    let mut official_state = None;
    let mut custom_state = None;
    let mut pending_messages = VecDeque::new();
    let mut pending_pong = None;
    let mut client_closed = false;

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

        let mut context = ResponsesWsContext {
            state: &state,
            headers: &headers,
            client_sender: &mut client_sender,
            official_socket: &mut official_socket,
            official_state: &mut official_state,
            custom_state: &mut custom_state,
        };
        if let Ok(route) = state
            .gateway
            .resolve_responses_route(&model, &headers, &body)
            .await
            && let Some((endpoint, upstream_model_id)) = route.native_responses()
            && !state.gateway.plan_required(&body, &route)
        {
            body["model"] = Value::String(upstream_model_id.to_owned());
            handle_official_ws_request(&mut context, endpoint, body, (upstream_model_id, &model))
                .await?;
            continue;
        }

        let custom_result = {
            let request = handle_custom_ws_request(&mut context, body, &model);
            tokio::pin!(request);
            loop {
                tokio::select! {
                    result = &mut request => break result,
                    incoming = client_receiver.next() => {
                        match incoming {
                            Some(Ok(message @ (AxumWsMessage::Text(_) | AxumWsMessage::Binary(_)))) => {
                                let message_bytes = match &message {
                                    AxumWsMessage::Text(text) => text.len(),
                                    AxumWsMessage::Binary(bytes) => bytes.len(),
                                    _ => 0,
                                };
                                let pending_bytes = pending_messages.iter().map(|message| match message {
                                    AxumWsMessage::Text(text) => text.len(),
                                    AxumWsMessage::Binary(bytes) => bytes.len(),
                                    _ => 0,
                                }).sum::<usize>();
                                if pending_messages.len() >= MAX_QUEUED_RESPONSES_WS_REQUESTS
                                    || pending_bytes.saturating_add(message_bytes)
                                        > super::request_body::MAX_REQUEST_BYTES
                                {
                                    client_closed = true;
                                    break Ok(());
                                }
                                pending_messages.push_back(message);
                            }
                            Some(Ok(AxumWsMessage::Ping(bytes))) => {
                                pending_pong = Some(bytes);
                            }
                            Some(Ok(AxumWsMessage::Pong(_))) => {}
                            Some(Ok(AxumWsMessage::Close(_))) | None => {
                                client_closed = true;
                                break Ok(());
                            }
                            Some(Err(error)) => break Err(error.into()),
                        }
                    }
                }
            }
        };
        if !client_closed && let Some(bytes) = pending_pong.take() {
            client_sender.send(AxumWsMessage::Pong(bytes)).await?;
        }
        custom_result?;
        if client_closed {
            return Ok(());
        }
    }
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
    let session = crate::gateway::stable_session_routing(context.headers, &body)?
        .filter(|routing| !routing.derived)
        .map(|routing| routing.context_hash_key);
    if context
        .official_state
        .as_ref()
        .is_some_and(|state| state.endpoint != *endpoint || state.session != session)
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
                    error,
                    "invalid_request_error",
                )
                .await?;
                return Ok(());
            }
        };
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
            let observation = context
                .state
                .gateway
                .official_prefix_observation(context.headers, &body);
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
            context
                .state
                .gateway
                .official_prefix_observation(context.headers, &body)?
        }
    };
    let mut usage_observer = observation.map(crate::gateway::UpstreamCacheObserver::new);
    let request_error = proxy_official_ws_request(
        context,
        endpoint,
        session,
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
        send_responses_ws_failure(context.client_sender, response_id, error, "server_error")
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
            send_responses_ws_failure(context.client_sender, None, error, "invalid_request_error")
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

async fn send_responses_ws_failure(
    client_sender: &mut ResponsesClientSender,
    response_id: Option<String>,
    error: impl std::fmt::Display,
    code: &str,
) -> anyhow::Result<()> {
    client_sender
        .send(AxumWsMessage::Text(
            crate::protocol::sse::response_failed_payload(
                response_id,
                None,
                error.to_string(),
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

fn tungstenite_to_axum_message(message: TungsteniteMessage) -> Option<AxumWsMessage> {
    match message {
        TungsteniteMessage::Text(text) => Some(AxumWsMessage::Text(text.to_string().into())),
        TungsteniteMessage::Binary(bytes) => Some(AxumWsMessage::Binary(bytes)),
        TungsteniteMessage::Ping(bytes) => Some(AxumWsMessage::Ping(bytes)),
        TungsteniteMessage::Pong(bytes) => Some(AxumWsMessage::Pong(bytes)),
        TungsteniteMessage::Close(_) => Some(AxumWsMessage::Close(None)),
        TungsteniteMessage::Frame(_) => None,
    }
}
