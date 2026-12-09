//! Gemini Developer API HTTP adapter. OAuth Code Assist / CloudCode is not this API.
use super::auth::check_gateway_auth;
use super::*;
use crate::protocol::gemini::inbound;
use axum::extract::Query;
use std::collections::HashMap;

// Models count image tiles differently. Use four Gemini 258-token tiles as a local estimate.
const ESTIMATED_TOKENS_PER_IMAGE: u64 = 4 * 258;

// Normalize the Gemini header only inside this adapter; never forward the client key.
fn auth_headers(mut headers: HeaderMap) -> Result<HeaderMap, GatewayError> {
    if let Some(key) = headers.remove("x-goog-api-key") {
        if headers.contains_key(header::AUTHORIZATION) || headers.contains_key("x-api-key") {
            return Err(GatewayError::BadRequest(
                "use only one gateway authentication header".to_owned(),
            ));
        }
        headers.insert("x-api-key", key);
    }
    Ok(headers)
}

pub(super) async fn models(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, GatewayError> {
    let headers = auth_headers(headers)?;
    check_gateway_auth(&state, &headers).await?;
    if !query.is_empty() {
        return Err(GatewayError::BadRequest(
            "model list query parameters are not supported".to_owned(),
        ));
    }
    let models = state.fetch_models().await?;
    let models: Vec<_> = models.iter().map(|model| model.id.as_str()).map(|id| json!({
        "name":format!("models/{id}"),"displayName":id,"supportedGenerationMethods":["generateContent","streamGenerateContent","countTokens"]
    })).collect();
    Ok(Json(json!({"models":models})).into_response())
}

pub(super) async fn generate(
    State(state): State<AppState>,
    Path(model_action): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, GatewayError> {
    let headers = auth_headers(headers)?;
    check_gateway_auth(&state, &headers).await?;
    let (model, action) = model_action
        .rsplit_once(':')
        .ok_or_else(|| GatewayError::BadRequest("missing Gemini model action".to_owned()))?;
    let streaming = match action {
        "generateContent" => false,
        "countTokens" => false,
        "streamGenerateContent" => true,
        _ => {
            return Err(GatewayError::BadRequest(
                "unsupported Gemini action".to_owned(),
            ));
        }
    };
    if query.keys().any(|key| key != "alt")
        || query
            .get("alt")
            .is_some_and(|alt| !streaming || alt != "sse")
    {
        return Err(GatewayError::BadRequest(
            "only alt=sse is supported; use x-goog-api-key for authentication".to_owned(),
        ));
    }
    if streaming && !query.contains_key("alt") {
        return Err(GatewayError::BadRequest(
            "streamGenerateContent requires alt=sse".to_owned(),
        ));
    }
    let body = super::request_body::parse_json(body).await?;
    let route = state.gateway.resolve_model_route(model).await?;
    if action != "countTokens"
        && state.coordinator_profile(&route).is_some()
        && !plain_coordinator_contents(&body)
    {
        return Err(GatewayError::BadRequest("Coordinator accepts plain Gemini text only; use Responses or the native executor for signed or stateful requests.".into()));
    }
    let has_inline_data = body["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|content| content["parts"].as_array())
        .flatten()
        .any(|part| part.get("inlineData").is_some());
    let converted = if has_inline_data {
        let model = model.to_owned();
        crate::images::run_image_work(move || inbound::to_responses(&body, &model)).await?
    } else {
        inbound::to_responses(&body, model)?
    };
    if action == "countTokens" {
        let input = converted["input"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| {
                if item["content"][0]["type"] == "input_image" {
                    ESTIMATED_TOKENS_PER_IMAGE
                } else {
                    crate::context::types::estimate_item_tokens(item)
                }
            })
            .fold(0_u64, u64::saturating_add);
        let tools = converted
            .get("tools")
            .map(|tools| crate::context::types::estimate_text_tokens(&tools.to_string()))
            .unwrap_or(0);
        // A provider that replaces the client system prompt sends its own, so
        // the estimate follows the outbound text rather than the inbound one.
        let system = match state.gateway.provider_system_prompt(model) {
            Some(prompt) => crate::context::types::estimate_text_tokens(prompt),
            None => converted
                .get("instructions")
                .and_then(Value::as_str)
                .map(crate::context::types::estimate_text_tokens)
                .unwrap_or(0),
        };
        return Ok((
            [("x-codex-mixin-token-count", "estimated")],
            Json(json!({"totalTokens":input.saturating_add(tools).saturating_add(system)})),
        )
            .into_response());
    }
    let stream =
        super::responses_http::stream_custom_responses(&state, &headers, converted, route).await?;
    if !streaming {
        let collected = crate::gateway::collect_response_stream(stream).await?;
        return Ok(Json(inbound::from_collected(collected, model)?).into_response());
    }
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(inbound::to_gemini_stream(
            stream,
            model.to_owned(),
        )))
        .map_err(|error| GatewayError::Other(error.into()))
}

fn plain_coordinator_contents(body: &Value) -> bool {
    body.as_object().is_some_and(|obj| obj.len() == 1)
        && body["contents"].as_array().is_some_and(|contents| {
            contents.iter().all(|content| {
                content
                    .as_object()
                    .is_some_and(|obj| obj.keys().all(|k| matches!(k.as_str(), "role" | "parts")))
                    && content["parts"].as_array().is_some_and(|parts| {
                        parts.iter().all(|p| {
                            p.as_object().is_some_and(|obj| obj.len() == 1) && p["text"].is_string()
                        })
                    })
            })
        })
}
