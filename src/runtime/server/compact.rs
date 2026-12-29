use std::borrow::Cow;
use std::collections::VecDeque;

use axum::Json;
use axum::body::Body;
use axum::http::{HeaderMap, header};
use axum::response::Response;
use futures_util::stream;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::config::ensure_compaction_secret;
use crate::context::checkpoint;
use crate::error::GatewayError;
use crate::gateway::{ContextBody, ResolvedModelRoute};
use crate::protocol::compaction::{self, CompactionSummary};

use super::auth::check_gateway_auth;
use super::{AppState, *};
use crate::upstream::{BoundResponsesEndpoint, forward_official_headers};

const LOCAL_TRANSCRIPT_MAX_JSON_BYTES: usize = 48 * 1024;
const EARLIER_TEXT_OMITTED: &str = "[earlier text omitted]\n";
const EMPTY_LOCAL_TRANSCRIPT: &str =
    "No text messages were retained from the compacted conversation.";

pub(super) async fn compact(
    state: AppState,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let mut body = super::request_body::parse_json(body).await?;
    validate_compact_request(&body)?;
    super::remote::check_model(&state, &headers, body["model"].as_str().unwrap_or_default())?;
    if let Some(response) = context_checkpoint_response(&state, &headers, &mut body).await? {
        return Ok(response);
    }
    let body = expand_archived_checkpoints(&state, &headers, body).await?;
    crate::gateway::GatewayExecutor::check_continuation(&headers, &body)?;
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("compact request missing model".to_owned()))?;
    match state.gateway.resolve_model_route(model).await? {
        ResolvedModelRoute::Provider {
            native_responses: Some(endpoint),
            upstream_model_id,
            ..
        } => forward_official_compact(&state, &endpoint, &upstream_model_id, &headers, body).await,
        ResolvedModelRoute::Provider { .. } => compact_custom_provider(body),
        ResolvedModelRoute::Fusion { profile_id } => {
            compact_fusion(&state, &headers, body, &profile_id).await
        }
    }
}

async fn compact_fusion(
    state: &AppState,
    headers: &HeaderMap,
    mut body: Value,
    profile_id: &str,
) -> Result<Response, GatewayError> {
    let final_model = state
        .config
        .fusion_profiles
        .iter()
        .find(|profile| profile.id == profile_id)
        .map(|profile| profile.active_model_now().to_owned())
        .ok_or_else(|| GatewayError::BadRequest(format!("unknown fusion profile: {profile_id}")))?;
    body["model"] = Value::String(final_model.clone());
    match state.gateway.resolve_model_route(&final_model).await? {
        ResolvedModelRoute::Provider {
            native_responses: Some(endpoint),
            upstream_model_id,
            ..
        } => forward_official_compact(state, &endpoint, &upstream_model_id, headers, body).await,
        ResolvedModelRoute::Provider { .. } => compact_custom_provider(body),
        ResolvedModelRoute::Fusion { .. } => Err(GatewayError::BadRequest(
            "fusion final model cannot reference another fusion profile".to_owned(),
        )),
    }
}

fn validate_compact_request(body: &Value) -> Result<(), GatewayError> {
    if body
        .get("model")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(GatewayError::BadRequest(
            "compact request missing model".to_owned(),
        ));
    }
    match body.get("input") {
        Some(Value::String(_)) | Some(Value::Array(_)) => Ok(()),
        Some(_) => Err(GatewayError::BadRequest(
            "compact input must be a string or array".to_owned(),
        )),
        None => Err(GatewayError::BadRequest(
            "compact request missing input".to_owned(),
        )),
    }
}

pub(super) fn compact_custom_provider(body: Value) -> Result<Response, GatewayError> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("compact request missing model".to_owned()))?
        .to_owned();
    compact_custom_provider_for_model(body, &model)
}

pub(super) fn compact_custom_provider_for_model(
    body: Value,
    response_model: &str,
) -> Result<Response, GatewayError> {
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let response = local_compaction_response(&body, response_model)?;
    compaction_http_response(response, stream)
}

fn compaction_http_response(response: Value, stream: bool) -> Result<Response, GatewayError> {
    if stream {
        let events = local_compaction_events(&response).into_iter().map(|event| {
            let event_name = event["type"].as_str().unwrap_or("response.completed");
            crate::protocol::sse::encode_event(event_name, &event)
                .map_err(|error| std::io::Error::other(error.to_string()))
        });
        return Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(stream::iter(events)))
            .map_err(|error| GatewayError::Other(error.into()));
    }
    Ok(Json(response).into_response())
}

/// Takes over compaction for an enabled session: the model is never asked to
/// summarize, because the archive already holds the conversation and the
/// client only has to keep a checkpoint bound to this session and revision.
///
/// Returns None when the feature is off or the request has no session
/// identity, so the existing summary flow stays in charge.
pub(super) async fn context_checkpoint_response(
    state: &AppState,
    headers: &HeaderMap,
    body: &mut Value,
) -> Result<Option<Response>, GatewayError> {
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    context_checkpoint(state, headers, ContextBody::Consume(body))
        .await?
        .map(|response| compaction_http_response(response, stream))
        .transpose()
}

/// With context management off, a session that still holds checkpoints is
/// restored from its archive before compaction, the same way an ordinary turn
/// is, so the new summary keeps the archived history.
async fn expand_archived_checkpoints(
    state: &AppState,
    headers: &HeaderMap,
    mut body: Value,
) -> Result<Value, GatewayError> {
    let Some(engine) = state.gateway.context_engine() else {
        return Ok(body);
    };
    let has_checkpoint = body
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(checkpoint::is_checkpoint_item));
    if !has_checkpoint {
        return Ok(body);
    }
    let selecting = engine.selecting_session.read().await;
    let Some(session) =
        crate::gateway::explicit_context_session(state.gateway.as_ref(), headers, &body)?
    else {
        return Ok(body);
    };
    let _lease = engine
        .acquire_lease(&session)
        .await
        .map_err(|error| GatewayError::BadRequest(error.to_string()))?;
    drop(selecting);
    let window_tokens = engine.settings().context_window_tokens.unwrap_or(0);
    let view = crate::gateway::context_input(
        &engine,
        &session,
        headers,
        ContextBody::Consume(&mut body),
        window_tokens,
    )
    .await?;
    body["input"] = Value::Array(view.items);
    if let Some(object) = body.as_object_mut() {
        object.remove("previous_response_id");
    }
    Ok(body)
}

pub(super) async fn context_checkpoint(
    state: &AppState,
    headers: &HeaderMap,
    request: ContextBody<'_>,
) -> Result<Option<Value>, GatewayError> {
    let Some(engine) = state.gateway.context_engine() else {
        return Ok(None);
    };
    if !engine.is_enabled() {
        return Ok(None);
    }
    let body: &Value = match &request {
        ContextBody::Consume(body) => body,
        ContextBody::Preserve(body) => body,
    };
    let selecting = engine.selecting_session.read().await;
    let Some(session) =
        crate::gateway::explicit_context_session(state.gateway.as_ref(), headers, body)?
    else {
        return Ok(None);
    };
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("compact request missing model".to_owned()))?
        .to_owned();
    let _lease = engine
        .acquire_lease(&session)
        .await
        .map_err(|error| GatewayError::BadRequest(error.to_string()))?;
    drop(selecting);
    let window_tokens = engine.settings().context_window_tokens.unwrap_or(0);
    let view =
        crate::gateway::context_input(&engine, &session, headers, request, window_tokens).await?;
    let secret = ensure_compaction_secret().map_err(GatewayError::Other)?;
    let (history_len, history_tip) = engine
        .history_anchor(&session)
        .map_err(GatewayError::Other)?;
    let token = checkpoint::encode(
        &model,
        &session,
        view.revision,
        history_len,
        history_tip,
        &secret,
    )?;
    let output = vec![json!({
        "type": "compaction",
        "id": format!("cmp_{}", Uuid::new_v4().simple()),
        "created_by": "codex-mixin",
        "encrypted_content": token
    })];
    let response_id = format!("resp_compact_{}", Uuid::new_v4().simple());
    // The synthetic response is the parent of the client's next turn, even
    // though no upstream call produced it. Recording it lets a reconnect or a
    // new WebSocket connection resolve the id and replay its checkpoint.
    engine
        .record_response(&session, &response_id, Some(view.revision), &output)
        .map_err(GatewayError::Other)?;
    let response = json!({
        "id": response_id,
        "object": "response",
        "created_at": unix_seconds()?,
        "status": "completed",
        "model": model,
        "output": output
    });
    Ok(Some(response))
}

pub(super) fn local_compaction_response(
    body: &Value,
    response_model: &str,
) -> Result<Value, GatewayError> {
    let token_model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("compact request missing model".to_owned()))?;
    let secret = ensure_compaction_secret().map_err(GatewayError::Other)?;
    let summary = local_compaction_summary(body, &secret)?;
    let token = compaction::encode(token_model, summary, &secret)?;
    let response_id = format!("resp_compact_{}", Uuid::new_v4().simple());
    let item_id = format!("cmp_{}", Uuid::new_v4().simple());
    Ok(json!({
        "id": response_id,
        "object": "response",
        "created_at": unix_seconds()?,
        "status": "completed",
        "model": response_model,
        "output": [{
            "type": "compaction",
            "id": item_id,
            "created_by": "codex-mixin",
            "encrypted_content": token
        }]
    }))
}

pub(super) fn local_compaction_events(response: &Value) -> [Value; 3] {
    let item = response["output"][0].clone();
    [
        json!({
            "type": "response.created",
            "response": {
                "id": response["id"],
                "object": "response",
                "status": "in_progress",
                "model": response["model"]
            }
        }),
        json!({
            "type": "response.output_item.done",
            "item": item
        }),
        json!({
            "type": "response.completed",
            "response": response
        }),
    ]
}

pub(super) fn is_v2_compaction_request(body: &Value) -> bool {
    body.get("input")
        .and_then(Value::as_array)
        .and_then(|input| input.last())
        .and_then(|item| item.get("type"))
        .and_then(Value::as_str)
        == Some("compaction_trigger")
}

pub(super) async fn prepare_v2_custom_compaction(
    state: &AppState,
    headers: &HeaderMap,
    body: &mut Value,
    route: &ResolvedModelRoute,
) -> Result<bool, GatewayError> {
    let token_model = match route {
        ResolvedModelRoute::Provider {
            native_responses: Some(_),
            ..
        } => return Ok(false),
        ResolvedModelRoute::Provider { .. } => None,
        ResolvedModelRoute::Fusion { profile_id } => {
            // A Fusion turn may run several different models. Even if its final
            // model is native, ordinary Fusion generation cannot compact history.
            let final_model = state
                .config
                .fusion_profiles
                .iter()
                .find(|profile| profile.id == *profile_id)
                .map(|profile| profile.active_model_now().to_owned())
                .ok_or_else(|| {
                    GatewayError::BadRequest(format!("unknown fusion profile: {profile_id}"))
                })?;
            if matches!(
                state.gateway.resolve_model_route(&final_model).await?,
                ResolvedModelRoute::Fusion { .. }
            ) {
                return Err(GatewayError::BadRequest(
                    "fusion final model cannot reference another fusion profile".to_owned(),
                ));
            }
            Some(final_model)
        }
    };

    let can_expand_checkpoints = state.gateway.context_engine().is_some()
        && crate::gateway::explicit_context_session(state.gateway.as_ref(), headers, body)?
            .is_some();
    validate_v2_compaction_items(body, can_expand_checkpoints)?;
    // Resolve the original session before changing its model. Archive replay
    // removes the trigger, so never re-dispatch the resulting body as a turn.
    *body = expand_archived_checkpoints(state, headers, body.take()).await?;
    if let Some(model) = token_model {
        body["model"] = Value::String(model);
    }
    Ok(true)
}

fn validate_v2_compaction_items(
    body: &Value,
    can_expand_checkpoints: bool,
) -> Result<(), GatewayError> {
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return Ok(());
    };
    let mut local_tokens = Vec::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("compaction") {
            continue;
        }
        if can_expand_checkpoints && checkpoint::is_checkpoint_item(item) {
            continue;
        }
        let Some(token) = item.get("encrypted_content").and_then(Value::as_str) else {
            return Err(GatewayError::BadRequest(
                "local V2 compaction cannot read this checkpoint; restore the original session and provider".to_owned(),
            ));
        };
        if !compaction::is_local_token(token) {
            return Err(GatewayError::BadRequest(
                "local V2 compaction cannot read this checkpoint; restore the original session and provider".to_owned(),
            ));
        }
        local_tokens.push(token);
    }
    if !local_tokens.is_empty() {
        let secret = ensure_compaction_secret()?;
        for token in local_tokens {
            compaction::decode(token, &secret)?;
        }
    }
    Ok(())
}

fn local_compaction_summary(body: &Value, secret: &str) -> Result<CompactionSummary, GatewayError> {
    let input = body
        .get("input")
        .ok_or_else(|| GatewayError::BadRequest("compact request missing input".to_owned()))?;
    let mut fragments = VecDeque::new();
    match input {
        Value::String(text) => push_fragment(&mut fragments, "user", text),
        Value::Array(items) => {
            let mut bytes = 0;
            for item in items {
                let count = fragments.len();
                append_local_fragment(item, secret, &mut fragments)?;
                if fragments.len() != count {
                    // Keep the fragment crossing the budget for the omission
                    // marker. Still decode every earlier checkpoint in order.
                    bytes += fragments.range(count..).map(String::len).sum::<usize>();
                    while let Some(first) = fragments.front()
                        && bytes - first.len() >= LOCAL_TRANSCRIPT_MAX_JSON_BYTES
                    {
                        bytes -= first.len();
                        fragments.pop_front();
                    }
                }
            }
        }
        _ => {
            return Err(GatewayError::BadRequest(
                "compact input must be a string or array".to_owned(),
            ));
        }
    }
    let transcript = retain_recent_fragments(fragments, LOCAL_TRANSCRIPT_MAX_JSON_BYTES);
    let transcript = fit_transcript_to_json_budget(transcript, LOCAL_TRANSCRIPT_MAX_JSON_BYTES)?;
    Ok(CompactionSummary {
        local_transcript: Some(transcript),
        goal: String::new(),
        constraints: Vec::new(),
        decisions: Vec::new(),
        files: Vec::new(),
        tool_results: Vec::new(),
        pending_work: Vec::new(),
    })
}

fn append_local_fragment(
    item: &Value,
    secret: &str,
    fragments: &mut VecDeque<String>,
) -> Result<(), GatewayError> {
    let item_type = item.get("type").and_then(Value::as_str);
    if item_type == Some("compaction") {
        if let Some(token) = item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .filter(|token| compaction::is_local_token(token))
        {
            let previous = compaction::decode(token, secret)?;
            push_fragment(
                fragments,
                "previous compacted context",
                &compaction::summary_text(&previous),
            );
        }
        return Ok(());
    }
    if item_type == Some("agent_message") {
        if let Some(text) = content_text(item.get("content")) {
            push_fragment(fragments, "agent", &text);
        }
        return Ok(());
    }
    if item_type.is_none() || item_type == Some("message") {
        let Some(role @ ("user" | "assistant")) = item.get("role").and_then(Value::as_str) else {
            return Ok(());
        };
        if let Some(text) = content_text(item.get("content")) {
            push_fragment(fragments, role, &text);
        }
    }
    Ok(())
}

fn content_text(content: Option<&Value>) -> Option<Cow<'_, str>> {
    match content? {
        Value::String(text) => (!text.is_empty()).then_some(Cow::Borrowed(text.as_str())),
        Value::Array(blocks) => {
            let mut parts = Vec::new();
            let mut remaining = LOCAL_TRANSCRIPT_MAX_JSON_BYTES;
            for text in blocks
                .iter()
                .rev()
                .filter(|block| {
                    matches!(
                        block.get("type").and_then(Value::as_str),
                        Some("input_text" | "output_text" | "text")
                    )
                })
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .filter(|text| !text.is_empty())
            {
                // Each preceding block contributes one newline to the join.
                if !parts.is_empty() {
                    remaining -= 1;
                }
                if text.len() >= remaining {
                    // Keep the entire code point straddling the cutoff so
                    // the final pass can truncate once, including the role.
                    parts.push(&text[text.floor_char_boundary(text.len() - remaining)..]);
                    break;
                }
                parts.push(text);
                remaining -= text.len();
            }
            match parts.as_slice() {
                [] => None,
                [text] => Some(Cow::Borrowed(text)),
                _ => {
                    parts.reverse();
                    Some(Cow::Owned(parts.join("\n")))
                }
            }
        }
        _ => None,
    }
}

fn push_fragment(fragments: &mut VecDeque<String>, role: &str, text: &str) {
    if !text.is_empty() {
        let start =
            text.floor_char_boundary(text.len().saturating_sub(LOCAL_TRANSCRIPT_MAX_JSON_BYTES));
        fragments.push_back(format!("[{role}]\n{}", &text[start..]));
    }
}

fn retain_recent_fragments(fragments: VecDeque<String>, max_bytes: usize) -> String {
    let mut remaining = max_bytes;
    let mut retained = Vec::new();
    for fragment in fragments.into_iter().rev() {
        let separator_bytes = usize::from(!retained.is_empty()) * 2;
        if remaining <= separator_bytes {
            break;
        }
        remaining -= separator_bytes;
        if fragment.len() <= remaining {
            remaining -= fragment.len();
            retained.push(fragment);
            continue;
        }
        retained.push(truncate_tail(&fragment, remaining));
        break;
    }
    if retained.is_empty() {
        return EMPTY_LOCAL_TRANSCRIPT.to_owned();
    }
    retained.reverse();
    retained.join("\n\n")
}

fn truncate_tail(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    if max_bytes <= EARLIER_TEXT_OMITTED.len() {
        return utf8_tail(value, max_bytes).to_owned();
    }
    format!(
        "{EARLIER_TEXT_OMITTED}{}",
        utf8_tail(value, max_bytes - EARLIER_TEXT_OMITTED.len())
    )
}

fn fit_transcript_to_json_budget(
    mut transcript: String,
    max_bytes: usize,
) -> Result<String, GatewayError> {
    while serde_json::to_vec(&transcript)?.len() > max_bytes {
        transcript = truncate_tail(&transcript, transcript.len().saturating_mul(3) / 4);
    }
    Ok(transcript)
}

fn utf8_tail(value: &str, max_bytes: usize) -> &str {
    let mut start = value.len().saturating_sub(max_bytes);
    while start < value.len() && !value.is_char_boundary(start) {
        start += 1;
    }
    &value[start..]
}

async fn forward_official_compact(
    state: &AppState,
    endpoint: &BoundResponsesEndpoint,
    upstream_model_id: &str,
    headers: &HeaderMap,
    mut body: Value,
) -> Result<Response, GatewayError> {
    if state
        .gateway
        .plugins
        .requires_request_policy(&endpoint.provider_id)
    {
        return Err(GatewayError::BadRequest(
            "required request policy cannot inspect official compaction".into(),
        ));
    }
    body["model"] = Value::String(upstream_model_id.to_owned());
    let budget = state
        .gateway
        .prepare_budget(&endpoint.provider_id, upstream_model_id, &mut body, true)
        .await?;
    let mut body = crate::gateway::prepare_compaction_replay(body, true).await?;
    let routing = crate::gateway::stable_session_routing(headers, &body)?;
    let (affinity_headers, _) = crate::upstream::prepare_official_session_affinity(
        headers,
        &mut body,
        routing.as_ref().map(|route| route.hash_key.as_str()),
    );
    let (authorization, account_id) = state
        .upstream
        .bound_responses_auth(endpoint, false)
        .await
        .map_err(GatewayError::Other)?;
    let mut url = endpoint.url.clone();
    let path = url.path().strip_suffix("/responses").ok_or_else(|| {
        GatewayError::Other(anyhow::anyhow!(
            "official responses URL must end with /responses"
        ))
    })?;
    url.set_path(&format!("{path}/responses/compact"));
    let mut request = state
        .upstream
        .official_request(reqwest::Method::POST, url, &endpoint.provider_id)
        .await?
        .header(header::AUTHORIZATION, authorization)
        .header(header::ACCEPT, "application/json, text/event-stream");
    if let Some(account_id) = account_id {
        request = request.header("chatgpt-account-id", account_id);
    }
    let request = forward_official_headers(request, &affinity_headers);
    let mut transport = state.upstream.clone();
    if budget.is_some() {
        std::sync::Arc::make_mut(&mut transport).budget = budget;
    }
    crate::protocol::call_ids::Projection::apply(&mut body, None);
    let upstream = transport.send_json(request, body, None).await?;
    let status = upstream.status();
    let content_type = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json")
        .to_owned();
    if !status.is_success() {
        return Err(
            crate::upstream::body::response_error(upstream, "official compact endpoint").await?,
        );
    }
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from_stream(upstream.bytes_stream()))
        .map_err(|error| GatewayError::Other(error.into()))
}

fn unix_seconds() -> Result<u64, GatewayError> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| GatewayError::Other(error.into()))?
        .as_secs())
}
