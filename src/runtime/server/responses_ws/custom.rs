use std::sync::Arc;

use axum::extract::ws::{Message as AxumWsMessage, WebSocket};
use axum::http::HeaderMap;
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::AppState;
use super::super::auth::stable_session_routing;
use super::super::compact;
use super::{ResponsesWsContext, take_custom_request_input};
use crate::context::client_tools::{DeltaInventory, RESEND_SCOPE, is_inventory};
use crate::error::{ErrorReason, GatewayError};
use crate::fusion::{FusionEngine, should_fuse_turn};
use crate::gateway::{RequestPlan, ResolvedModelRoute, StreamedResponseOutput};
use crate::protocol::convert::collaboration;
use crate::protocol::sse::SseDecoder;
use crate::provider::ProviderPreset;

#[derive(Debug)]
pub(super) struct CustomWebSocketState {
    pub(super) response_id: String,
    model: String,
    route: ResolvedModelRoute,
    history: Vec<Value>,
    collaboration_tool: Option<Value>,
    // Only the same validated socket, route and response can use this prefix.
    // A reconnect has to present its own current declarations.
    checkpoint_inventory: DeltaInventory,
    pub(super) session: Option<String>,
}

fn owned_account_collaboration_tool(
    state: &AppState,
    route: &ResolvedModelRoute,
    body: &Value,
) -> Option<Value> {
    let ResolvedModelRoute::Provider { provider_id, .. } = route else {
        return None;
    };
    let tools = body.get("tools")?.as_array()?;
    let provider = state.providers.provider(provider_id)?;
    if provider.definition().preset_id.as_deref() != Some(ProviderPreset::OpenAi.as_str()) {
        return None;
    }
    tools
        .iter()
        .find(|tool| tool["type"] == "namespace" && tool["name"] == collaboration::NAMESPACE)
        .cloned()
}

fn local_account_collaboration_tool(
    state: &AppState,
    route: &ResolvedModelRoute,
    body: &mut Value,
) -> anyhow::Result<Option<Value>> {
    let tool = owned_account_collaboration_tool(state, route, body);
    if tool.is_some() {
        // Local completions skip the upstream adapter. Apply its normal checks
        // before keeping a declaration, and leave the history in client form.
        let saved = collaboration::prepare_request(body, None)?;
        collaboration::restore_request(body, saved);
    }
    Ok(tool)
}

pub(super) async fn run_custom_ws_request(
    context: &mut ResponsesWsContext<'_>,
    body: &mut Value,
) -> anyhow::Result<Option<CustomWebSocketState>> {
    let headers = crate::upstream::responses_lite_frame_headers(context.headers, body);
    let mut inherited_window = None;
    let keep_chained_id = expand_custom_websocket_history(
        context.state,
        &headers,
        body,
        context.custom_state.take(),
        &mut inherited_window,
    )
    .await?;
    if compact::is_v2_compaction_request(body) {
        let requested_model = body
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("custom request is missing model"))?
            .to_owned();
        let route = context
            .state
            .gateway
            .resolve_responses_route(&requested_model, &headers, body)
            .await?;
        // A local completion still validates collaboration tools against the client input.
        let response = match compact::context_checkpoint(
            context.state,
            &headers,
            crate::gateway::ContextBody::Preserve(body),
        )
        .await?
        {
            Some(response) => Some(response),
            None if compact::prepare_v2_custom_compaction(
                context.state,
                &headers,
                body,
                &route,
            )
            .await? =>
            {
                Some(compact::local_compaction_response(body, &requested_model)?)
            }
            None => None,
        };
        if let Some(response) = response {
            let collaboration_tool = local_account_collaboration_tool(context.state, &route, body)?;
            if let Some(anchor) = context.anchor {
                anchor
                    .socket_turn(&requested_model, &[])
                    .checkpoint(&response)
                    .await;
            }
            return complete_custom_compaction(
                context.client_sender,
                response,
                requested_model,
                collaboration_tool,
                route,
            )
            .await
            .map(Some);
        }
    }
    if is_noop_responses_ws_request(body) {
        return complete_custom_noop(
            context.state,
            &headers,
            context.client_sender,
            body.take(),
            context.anchor,
        )
        .await
        .map(Some);
    }
    strip_custom_websocket_envelope(body, keep_chained_id);
    proxy_custom_responses_ws(
        context.state,
        &headers,
        context.client_sender,
        body.take(),
        inherited_window,
        context.anchor,
    )
    .await
}

async fn complete_custom_compaction(
    client_sender: &mut SplitSink<WebSocket, AxumWsMessage>,
    mut response: Value,
    model: String,
    collaboration_tool: Option<Value>,
    route: ResolvedModelRoute,
) -> anyhow::Result<CustomWebSocketState> {
    for event in compact::local_compaction_events(&response) {
        client_sender
            .send(AxumWsMessage::Text(event.to_string().into()))
            .await?;
    }
    let response_id = response["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("local compaction response is missing its id"))?
        .to_owned();
    let history = std::mem::take(
        response
            .get_mut("output")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| anyhow::anyhow!("local compaction response is missing its output"))?,
    );
    Ok(CustomWebSocketState {
        response_id,
        model,
        route,
        history,
        collaboration_tool,
        checkpoint_inventory: DeltaInventory::Absent,
        session: None,
    })
}

fn is_noop_responses_ws_request(body: &Value) -> bool {
    if body.get("generate").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    body.get("input")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
}

fn strip_custom_websocket_envelope(body: &mut Value, keep_chained_id: bool) {
    if let Some(body) = body.as_object_mut() {
        body.remove("type");
        if !keep_chained_id {
            body.remove("previous_response_id");
        }
    }
}

fn checkpoint_inventory_for_frame(
    body: &Value,
    scoped: bool,
    inherited_window: Option<Arc<[Value]>>,
) -> DeltaInventory {
    if let Some(catalog) = inherited_window {
        DeltaInventory::LocalWindow(catalog)
    } else if scoped
        && body.get("tools").is_none()
        && body.get("tool_choice").is_none_or(|v| v == "auto")
        && let Some(catalog) = body["input"]
            .as_array()
            .and_then(|i| crate::protocol::convert::lite_window::declarations(i))
    {
        DeltaInventory::LocalWindow(Arc::from(catalog.into_owned()))
    } else {
        DeltaInventory::capture(body, scoped)
    }
}

fn custom_event(
    mut kind: Option<String>,
    data: &str,
) -> anyhow::Result<(Option<String>, Option<Value>)> {
    let payload = match kind.as_deref() {
        Some("response.completed") => Some(serde_json::from_str::<Value>(data)?),
        None | Some("message" | "response.output_item.done") => {
            serde_json::from_str::<Value>(data).ok()
        }
        _ => None,
    };
    if matches!(kind.as_deref(), None | Some("message"))
        && let Some(payload_kind) = payload
            .as_ref()
            .and_then(|payload| payload["type"].as_str())
    {
        kind = Some(payload_kind.to_owned());
    }
    Ok((kind, payload))
}

async fn proxy_custom_responses_ws(
    state: &AppState,
    headers: &HeaderMap,
    client_sender: &mut SplitSink<WebSocket, AxumWsMessage>,
    mut body: Value,
    inherited_window: Option<Arc<[Value]>>,
    anchor: Option<&super::Anchor>,
) -> anyhow::Result<Option<CustomWebSocketState>> {
    let requested_model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("custom request is missing model"))?
        .to_owned();
    let route = state
        .gateway
        .resolve_responses_route(&requested_model, headers, &body)
        .await
        .map_err(anyhow::Error::from)?;
    let model = requested_model;
    let collaboration_tool = owned_account_collaboration_tool(state, &route, &body);
    let context_engine = if matches!(&route, ResolvedModelRoute::Fusion { .. }) {
        None
    } else {
        state
            .gateway
            .context_engine()
            .filter(|engine| engine.is_enabled())
    };
    let context_session = if context_engine.is_some() {
        crate::gateway::explicit_context_session(state.gateway.as_ref(), headers, &body)?
    } else {
        None
    };
    let scoped = context_session.is_some() && crate::upstream::uses_responses_lite(headers);
    let checkpoint_inventory = match &state.gateway.grant_catalog {
        Some(grant) => grant.for_socket(),
        None => checkpoint_inventory_for_frame(&body, scoped, inherited_window),
    };
    let input = body["input"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("custom request input must be an array"))?;
    let mut turn = anchor.map(|a| a.socket_turn(&model, input));
    let provider_routing = stable_session_routing(headers, &body)?;
    let mut preserved_history = None;
    let (stream, returned_body) = match &route {
        ResolvedModelRoute::Provider { .. } => {
            let mut plan = RequestPlan::from_route(
                route.clone(),
                body,
                provider_routing,
                Some(model.clone()),
            )?;
            plan.live_catalog = checkpoint_inventory.live_catalog();
            let target = plan.target.clone();
            let failed = |_: &GatewayError| {
                state
                    .gateway
                    .plugins
                    .record_turn_error(&target.provider_id, &target.upstream_model_id)
            };
            if context_session.is_some() {
                (
                    state
                        .gateway
                        .stream(plan, headers)
                        .await
                        .inspect_err(failed)?,
                    None,
                )
            } else {
                let (stream, body) = state
                    .gateway
                    .stream_and_return_body(plan, headers)
                    .await
                    .inspect_err(failed)?;
                (stream, Some(body))
            }
        }
        ResolvedModelRoute::Fusion { profile_id } => {
            let profile = state
                .config
                .fusion_profiles
                .iter()
                .find(|profile| profile.id == *profile_id)
                .ok_or_else(|| anyhow::anyhow!("unknown fusion profile: {profile_id}"))?;
            let engine = FusionEngine::new(state.gateway.as_ref(), profile, Some(&model))
                .with_headers(headers.clone())
                .with_runtime(std::sync::Arc::clone(&state.fusion));
            if should_fuse_turn(&body) {
                preserved_history = Some(
                    body.get("input")
                        .and_then(Value::as_array)
                        .cloned()
                        .expect("validated custom request input"),
                );
                let stream = engine.stream_with_routing(body, provider_routing);
                (stream, None)
            } else {
                body["stream"] = Value::Bool(true);
                let (stream, body) = match engine
                    .stream_final_continuation_and_body(body, provider_routing.as_ref())
                    .await
                {
                    Ok(result) => result,
                    Err(error) if crate::gateway::upstream_failure_reason(&error).is_some() => {
                        // A valid tool continuation can fail before a stream
                        // exists. Keep provider details out of the client frame.
                        super::send_responses_ws_failure(
                            client_sender,
                            None,
                            Some(&model),
                            ErrorReason::of(&error)
                                .unwrap_or(ErrorReason::ProviderUnavailable)
                                .describe("upstream request failed"),
                            "server_error",
                        )
                        .await?;
                        return Ok(None);
                    }
                    Err(other) => return Err(other.into()),
                };
                (stream, Some(body))
            }
        }
    };
    let stream = match &route {
        ResolvedModelRoute::Provider {
            provider_id,
            upstream_model_id,
            ..
        } => state
            .gateway
            .plugins
            .observe_turn(stream, provider_id, upstream_model_id),
        ResolvedModelRoute::Fusion { profile_id } => state
            .gateway
            .plugins
            .observe_turn(stream, "fusion", profile_id),
    };
    tokio::pin!(stream);
    let mut decoder = SseDecoder::default();
    let mut completed_response = None;
    let mut observed_output = StreamedResponseOutput::default();
    let mut failed = false;
    while let Some(chunk) = stream.next().await {
        let bytes = match chunk {
            Ok(bytes) => bytes,
            Err(never) => match never {},
        };
        for event in decoder.push(&bytes) {
            let (kind, mut payload) = custom_event(event.event, &event.data)?;
            if kind.as_deref() == Some("response.completed") && completed_response.is_none() {
                let mut response = payload
                    .as_mut()
                    .and_then(|value| value.get_mut("response"))
                    .map(Value::take)
                    .ok_or_else(|| anyhow::anyhow!("custom completion is missing its response"))?;
                // Fail before emitting completion if this response cannot be replayed.
                std::mem::take(&mut observed_output).fill(&mut response)?;
                super::Turn::record_socket(turn.take(), Some(&response), &[]).await;
                completed_response = Some(response);
            }
            let event_bytes = event.data.len();
            client_sender
                .send(AxumWsMessage::Text(event.data.into()))
                .await?;
            match (kind.as_deref(), payload) {
                (Some("response.output_item.done"), Some(payload)) => {
                    observed_output.observe(&payload, event_bytes);
                }
                (Some("response.failed" | "response.incomplete"), _) => failed = true,
                _ => {}
            }
        }
    }
    if failed {
        return Ok(None);
    }
    let mut response = completed_response
        .ok_or_else(|| anyhow::anyhow!("custom upstream ended without a terminal response"))?;
    let response_id = response
        .get("id")
        .and_then(Value::as_str)
        .filter(|response_id| !response_id.is_empty())
        .ok_or_else(|| anyhow::anyhow!("custom completed response is missing id"))?
        .to_owned();
    let output = response
        .get_mut("output")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| anyhow::anyhow!("custom completed response output must be an array"))?;
    let mut history = if let Some(session) = context_session {
        let engine = context_engine
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("context engine disappeared during WebSocket turn"))?;
        let secret = crate::config::ensure_compaction_secret()?;
        let token = engine.checkpoint_token(&session, &model, &secret)?;
        vec![json!({
            "type": "compaction",
            "id": format!("cmp_{}", Uuid::new_v4().simple()),
            "created_by": "codex-mixin",
            "encrypted_content": token
        })]
    } else {
        match returned_body {
            Some(mut body) => take_custom_request_input(&mut body)?,
            None => preserved_history.expect("fusion request history was preserved"),
        }
    };
    history.append(output);
    Ok(Some(CustomWebSocketState {
        response_id,
        model,
        route,
        history,
        collaboration_tool,
        checkpoint_inventory,
        session: None,
    }))
}

async fn expand_custom_websocket_history(
    app_state: &AppState,
    headers: &HeaderMap,
    body: &mut Value,
    state: Option<CustomWebSocketState>,
    inherited_window: &mut Option<Arc<[Value]>>,
) -> anyhow::Result<bool> {
    let Some(previous_response_id) = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Ok(false);
    };
    let incremental_input = body
        .get_mut("input")
        .map(Value::take)
        .ok_or_else(|| anyhow::anyhow!("custom incremental input must be an array"))?;
    let Value::Array(incremental_input) = incremental_input else {
        anyhow::bail!("custom incremental input must be an array");
    };
    let state = state.filter(|state| state.response_id == previous_response_id);
    let Some(state) = state else {
        // A reconnect, or a compaction served by another HTTP request, drops
        // the per-connection history while the client still chains its next
        // turn to that response id. A named context session keeps the response
        // anchors, including expired originals, so the gateway rebuilds the
        // turn itself when the id stays in place.
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("custom request is missing model"))?;
        let route = app_state
            .gateway
            .resolve_responses_route(model, headers, body)
            .await
            .map_err(anyhow::Error::from)?;
        if !matches!(route, ResolvedModelRoute::Fusion { .. })
            && chains_through_context(app_state, headers, body)?
        {
            body["input"] = Value::Array(incremental_input);
            return Ok(true);
        }
        anyhow::bail!(ErrorReason::SessionExpired.error(format!(
            "unknown custom previous_response_id: {previous_response_id}"
        )));
    };
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("custom request is missing model"))?;
    let route = app_state
        .gateway
        .resolve_responses_route(model, headers, body)
        .await
        .map_err(anyhow::Error::from)?;
    if route != state.route {
        anyhow::bail!(ErrorReason::SessionExpired.error(format!(
            "custom previous_response_id belongs to model {}",
            state.model
        )));
    }
    let same_model = model == state.model;
    let mut full_input = state.history;
    if same_model
        && body.get("tools").is_none()
        && crate::upstream::uses_responses_lite(headers)
        && body["tool_choice"] != "none"
    {
        let new_inventory = incremental_input.iter().any(is_inventory);
        match state.checkpoint_inventory {
            // A local context checkpoint stands in for the previous client
            // history. Apply only this validated response's current catalog
            // and the new delta; a reconnect has no such connection state.
            DeltaInventory::LocalWindow(previous) => {
                anyhow::ensure!(
                    body.get("tool_choice").is_none_or(|v| v == "auto")
                        && !incremental_input.iter().any(|i| matches!(
                            i["type"].as_str(),
                            Some("compaction" | "context_compaction")
                        )),
                    ErrorReason::SessionExpired.error(RESEND_SCOPE)
                );
                let current = crate::protocol::convert::lite_window::apply_changes(
                    std::borrow::Cow::Borrowed(&previous),
                    &incremental_input,
                )
                .ok_or_else(|| anyhow::anyhow!(ErrorReason::SessionExpired.error(RESEND_SCOPE)))?;
                let current: Arc<[Value]> = Arc::from(current.into_owned());
                // A native fallback must retain the Lite representation. Replay
                // the previous window in input, followed by the actual delta;
                // only local translating attempts use the new full catalog.
                if full_input
                    .first()
                    .is_some_and(crate::context::checkpoint::is_checkpoint_item)
                {
                    full_input.insert(
                        0,
                        json!({"type":"additional_tools", "role":"developer",
                        "tools":previous.as_ref()}),
                    );
                }
                // With Context off the exact declaration items are still in
                // the socket's full history. Do not inject a second catalog.
                *inherited_window = Some(current);
            }
            _ if new_inventory => {}
            // The compact local state replaces the original client prefix. Here
            // the incoming delta explicitly names that earlier response.
            DeltaInventory::Current(current) => full_input.insert(0, current),
            DeltaInventory::FullRequestRequired => {
                anyhow::bail!(ErrorReason::SessionExpired.error(RESEND_SCOPE))
            }
            DeltaInventory::Absent => {}
        }
    }
    // A named account gets a fresh HTTP request for each WebSocket turn.
    // Only omission inherits its prior declaration; an explicit list replaces it.
    if same_model
        && body.get("tools").is_none()
        && let Some(tool) = state.collaboration_tool
    {
        body["tools"] = Value::Array(vec![tool]);
    }
    full_input.extend(incremental_input);
    body["input"] = Value::Array(full_input);
    Ok(false)
}

/// A chained request can be served from the context archive when the
/// connection-local history is gone. Only an explicitly named session is
/// reproducible: derived identities depend on the request body, which a
/// chained delta no longer carries.
fn chains_through_context(
    app_state: &AppState,
    headers: &HeaderMap,
    body: &Value,
) -> anyhow::Result<bool> {
    let Some(engine) = app_state.gateway.context_engine() else {
        return Ok(false);
    };
    if !engine.is_enabled() {
        return Ok(false);
    }
    crate::gateway::explicit_context_session(app_state.gateway.as_ref(), headers, body)
        .map(|session| session.is_some())
        .map_err(anyhow::Error::from)
}

async fn complete_custom_noop(
    state: &AppState,
    headers: &HeaderMap,
    client_sender: &mut SplitSink<WebSocket, AxumWsMessage>,
    mut body: Value,
    anchor: Option<&super::Anchor>,
) -> anyhow::Result<CustomWebSocketState> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("custom noop request is missing model"))?;
    let model = model.to_owned();
    let route = state
        .gateway
        .resolve_responses_route(&model, headers, &body)
        .await
        .map_err(anyhow::Error::from)?;
    let collaboration_tool = local_account_collaboration_tool(state, &route, &mut body)?;
    let history = take_custom_request_input(&mut body)?;
    let response_id = format!("resp_{}", Uuid::new_v4().simple());
    if let Some(anchor) = anchor {
        anchor
            .socket_turn(&model, &history)
            .record(&json!({"id": response_id, "status": "completed", "output": []}))
            .await;
    }
    for status in ["in_progress", "completed"] {
        client_sender
            .send(AxumWsMessage::Text(
                json!({
                    "type": if status == "completed" { "response.completed" } else { "response.created" },
                    "response": {
                        "id": response_id,
                        "object": "response",
                        "status": status,
                        "output": []
                    }
                })
                .to_string()
                .into(),
            ))
            .await?;
    }
    tracing::debug!(route = "custom_ws_noop", "completed noop responses request");
    Ok(CustomWebSocketState {
        response_id,
        model,
        route,
        history,
        collaboration_tool,
        checkpoint_inventory: DeltaInventory::Absent,
        session: None,
    })
}
