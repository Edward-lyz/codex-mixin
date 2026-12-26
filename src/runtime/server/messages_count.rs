//! Local Messages preflight. Like Gemini countTokens, this never starts a turn.
use super::auth::check_gateway_auth;
use super::*;
use crate::anthropic::ContentBlock;
use crate::context::types::{estimate_item_tokens, estimate_text_tokens};

// Budget a representative 1 MP image (36 x 36 visual patches). Do not fetch
// remote sources, decode attachments, or tokenize base64 as conversation text.
const IMAGE_TOKENS: u64 = 36 * 36;

pub(super) async fn count_tokens(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let body = super::request_body::parse_json(body).await?;
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("missing model".to_owned()))?;
    if let ResolvedModelRoute::Provider {
        catalog_slug,
        native_responses: None,
        ..
    } = state.gateway.resolve_count_route(model).await?
    {
        let resolved = state.gateway.resolved_provider_model(&catalog_slug)?;
        state
            .gateway
            .require_managed_client(resolved.provider, &headers)
            .await?;
    }
    let input_tokens = tokio::task::spawn_blocking(move || estimate_input(body))
        .await
        .map_err(|error| GatewayError::Other(error.into()))??;
    Ok((
        [("x-codex-mixin-token-count", "estimated")],
        Json(json!({"input_tokens":input_tokens})),
    )
        .into_response())
}

fn estimate_input(mut body: Value) -> Result<u64, GatewayError> {
    let messages = body
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .filter(|messages| !messages.is_empty())
        .ok_or_else(|| GatewayError::BadRequest("missing messages".to_owned()))?;
    let mut total = 0_u64;
    for message in messages {
        if !matches!(message["role"].as_str(), Some("user" | "assistant")) {
            return Err(GatewayError::BadRequest("invalid message role".to_owned()));
        }
        let content = message
            .get_mut("content")
            .ok_or_else(|| GatewayError::BadRequest("message missing content".to_owned()))?;
        // Per-message framing, matching the existing context item estimator.
        total = total
            .saturating_add(4)
            .saturating_add(estimate_content(content)?);
    }
    if let Some(system) = body.get_mut("system").filter(|value| !value.is_null()) {
        total = total.saturating_add(estimate_content(system)?);
    }
    if let Some(tools) = body.get("tools") {
        let tools = tools
            .as_array()
            .ok_or_else(|| GatewayError::BadRequest("tools must be an array".to_owned()))?;
        for tool in tools {
            if !tool.is_object() {
                return Err(GatewayError::BadRequest("invalid tool".to_owned()));
            }
            total = total.saturating_add(estimate_item_tokens(tool));
        }
    }
    if let Some(choice) = body.get("tool_choice").filter(|value| !value.is_null()) {
        total = total.saturating_add(estimate_item_tokens(choice));
    }
    Ok(total)
}

// Hosted result envelopes also carry encrypted search pages, signatures and
// file payloads. Count only user-visible fields, including nested results.
fn hosted_result_tokens(value: &Value) -> u64 {
    match value {
        Value::String(text) => estimate_text_tokens(text),
        Value::Array(items) => items
            .iter()
            .map(hosted_result_tokens)
            .fold(0, u64::saturating_add),
        Value::Object(fields) => [
            "stdout", "stderr", "text", "title", "url", "message", "content",
        ]
        .into_iter()
        .filter_map(|key| fields.get(key))
        .map(hosted_result_tokens)
        .fold(0, u64::saturating_add),
        _ => 0,
    }
}

fn estimate_content(content: &mut Value) -> Result<u64, GatewayError> {
    if let Some(text) = content.as_str() {
        return Ok(estimate_text_tokens(text));
    }
    let blocks = content
        .as_array_mut()
        .ok_or_else(|| GatewayError::BadRequest("content must be a string or array".to_owned()))?;
    let mut total = 0_u64;
    for block in blocks {
        match block["type"].as_str() {
            Some("server_tool_use") => {
                // Same name and input fields as a client-side tool call.
                block["type"] = json!("tool_use");
            }
            Some(kind) if kind.ends_with("_tool_result") => {
                let result = block.get("content").ok_or_else(|| {
                    GatewayError::BadRequest("hosted tool result missing content".to_owned())
                })?;
                total = total.saturating_add(hosted_result_tokens(result));
                continue;
            }
            _ => {}
        }
        // Claude Code returns names of deferred tools inside tool results.
        if block["type"] == "tool_reference" {
            let name = block["tool_name"].as_str().ok_or_else(|| {
                GatewayError::BadRequest("tool reference missing tool_name".to_owned())
            })?;
            total = total.saturating_add(estimate_text_tokens(name));
            continue;
        }
        // Consume parsed fields instead of cloning the prompt's attachments.
        let block: ContentBlock = serde_json::from_value(block.take()).map_err(|_| {
            GatewayError::BadRequest("invalid or unsupported content block".to_owned())
        })?;
        let tokens = match block {
            ContentBlock::Text { text } => estimate_text_tokens(&text),
            ContentBlock::Thinking { thinking, .. } => estimate_text_tokens(&thinking),
            ContentBlock::RedactedThinking { .. } => 0,
            ContentBlock::Image { source } => {
                let supported = match source["type"].as_str() {
                    Some("base64") => {
                        source["media_type"].is_string() && source["data"].is_string()
                    }
                    Some("url") => source["url"].is_string(),
                    Some("file") => source["file_id"].is_string(),
                    _ => false,
                };
                if !supported {
                    return Err(GatewayError::BadRequest("invalid image source".to_owned()));
                }
                IMAGE_TOKENS
            }
            ContentBlock::ToolUse { name, input, .. } => {
                estimate_text_tokens(&name).saturating_add(estimate_item_tokens(&input))
            }
            ContentBlock::ToolResult { mut content, .. } => estimate_content(&mut content)?,
        };
        total = total.saturating_add(tokens);
    }
    Ok(total)
}
