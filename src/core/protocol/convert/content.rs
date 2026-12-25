use super::tools::upstream_client_tool_name;
use super::*;
use crate::protocol::compaction::{self, SecretSource};

const ANTHROPIC_THINKING_PREFIX: &str = "codex-mixin:anthropic-thinking:v1:";
const ANTHROPIC_UNSIGNED_THINKING_PREFIX: &str = "codex-mixin:anthropic-unsigned-thinking:v1:";
// Wire value stays byte-identical for sessions already carrying this marker.
const UNSIGNED_THINKING_REPLAY_PREFIX: &str = "codex-mixin:baidu-unsigned-thinking:v1:";

pub(crate) fn is_gateway_thinking(encrypted_content: &str) -> bool {
    encrypted_content.starts_with(ANTHROPIC_THINKING_PREFIX)
        || encrypted_content.starts_with(ANTHROPIC_UNSIGNED_THINKING_PREFIX)
        || encrypted_content.starts_with(UNSIGNED_THINKING_REPLAY_PREFIX)
}

/// Recover the plaintext carried by a Mixin-owned thinking token.
///
/// Redacted Anthropic blocks deliberately have no readable thinking text.
pub(crate) fn gateway_thinking_text(encrypted_content: &str) -> Option<String> {
    let payload = if let Some(payload) = encrypted_content.strip_prefix(ANTHROPIC_THINKING_PREFIX) {
        let block: ContentBlock = serde_json::from_str(payload).ok()?;
        match block {
            ContentBlock::Thinking { thinking, .. } => thinking,
            ContentBlock::RedactedThinking { .. } => return None,
            _ => return None,
        }
    } else if let Some(payload) = encrypted_content.strip_prefix(ANTHROPIC_UNSIGNED_THINKING_PREFIX)
    {
        serde_json::from_str::<Value>(payload)
            .ok()?
            .get("thinking")?
            .as_str()?
            .to_owned()
    } else {
        let payload = encrypted_content.strip_prefix(UNSIGNED_THINKING_REPLAY_PREFIX)?;
        serde_json::from_str::<Value>(payload)
            .ok()?
            .get("thinking")?
            .as_str()?
            .to_owned()
    };
    (!payload.is_empty()).then_some(payload)
}

pub(super) fn append_input_item(
    item: &Value,
    system: &mut Vec<ContentBlock>,
    messages: &mut Vec<Message>,
    use_mcp_bridge_names: bool,
    replay_model: Option<&str>,
    allow_unsigned_thinking_replay: bool,
    compaction_secret: SecretSource<'_>,
) -> Result<(), GatewayError> {
    // OpenCode and DSH send message items without the Responses envelope type.
    // Accept only that unambiguous shape; all other missing-type items still fail fast.
    let item_type = item
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| {
            (item.get("role").and_then(Value::as_str).is_some() && item.get("content").is_some())
                .then_some("message")
        })
        .ok_or_else(|| GatewayError::BadRequest("input item missing type".to_owned()))?;
    match item_type {
        "compaction" => {
            let token = item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    GatewayError::BadRequest("compaction item missing encrypted_content".to_owned())
                })?;
            if !compaction::is_local_token(token) {
                tracing::warn!(
                    model = replay_model.unwrap_or("<unknown>"),
                    "ignoring opaque compaction checkpoint from another provider"
                );
                return Ok(());
            }
            let summary = compaction::decode(token, &compaction_secret()?)?;
            system.push(ContentBlock::Text {
                text: compaction::summary_text(&summary),
            });
        }
        "message" => {
            let role = item
                .get("role")
                .and_then(Value::as_str)
                .ok_or_else(|| GatewayError::BadRequest("message item missing role".to_owned()))?;
            let content = convert_content(item.get("content"), role)?;
            match role {
                // Only the leading run of developer messages is a system prompt.
                // Codex appends one later in the history every turn, such as
                // `<workspace_context>`, and lifting those into `system` would
                // prepend new bytes ahead of the whole transcript and drop the
                // provider's prefix cache on every single turn. They also belong
                // at the point in time they describe, not at the top.
                "developer" | "system" => {
                    if messages.is_empty() {
                        system.extend(content);
                    } else {
                        messages.push(Message {
                            role: "user".to_owned(),
                            content,
                        });
                    }
                }
                "user" | "assistant" => messages.push(Message {
                    role: role.to_owned(),
                    content,
                }),
                other => {
                    return Err(GatewayError::BadRequest(format!(
                        "unsupported message role: {other}"
                    )));
                }
            }
        }
        "function_call" => {
            let call_id = item.get("call_id").and_then(Value::as_str).ok_or_else(|| {
                GatewayError::BadRequest("function_call missing call_id".to_owned())
            })?;
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| GatewayError::BadRequest("function_call missing name".to_owned()))?;
            let upstream_name = item.get("namespace").and_then(Value::as_str).map_or_else(
                || name.to_owned(),
                |namespace| format!("{namespace}__{name}"),
            );
            let input = match item.get("arguments") {
                Some(Value::String(arguments)) => {
                    serde_json::from_str(arguments).map_err(|err| {
                        GatewayError::BadRequest(format!(
                            "function_call arguments are not JSON: {err}"
                        ))
                    })?
                }
                Some(Value::Object(_)) => item["arguments"].clone(),
                Some(Value::Null) | None => {
                    return Err(GatewayError::BadRequest(
                        "function_call missing arguments".to_owned(),
                    ));
                }
                Some(other) => {
                    return Err(GatewayError::BadRequest(format!(
                        "function_call arguments must be a JSON string or object, got {other}"
                    )));
                }
            };
            messages.push(Message {
                role: "assistant".to_owned(),
                content: vec![ContentBlock::ToolUse {
                    id: call_id.to_owned(),
                    name: upstream_client_tool_name(&upstream_name, use_mcp_bridge_names),
                    input,
                }],
            });
        }
        "function_call_output" | "custom_tool_call_output" => {
            let call_id = item.get("call_id").and_then(Value::as_str).ok_or_else(|| {
                GatewayError::BadRequest("function_call_output missing call_id".to_owned())
            })?;
            let output = tool_output_for_anthropic(item.get("output"))?;
            messages.push(Message {
                role: "user".to_owned(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: call_id.to_owned(),
                    content: output,
                }],
            });
        }
        "custom_tool_call" => {
            let call_id = item.get("call_id").and_then(Value::as_str).ok_or_else(|| {
                GatewayError::BadRequest("custom_tool_call missing call_id".to_owned())
            })?;
            let name = item.get("name").and_then(Value::as_str).ok_or_else(|| {
                GatewayError::BadRequest("custom_tool_call missing name".to_owned())
            })?;
            let input = item.get("input").and_then(Value::as_str).ok_or_else(|| {
                GatewayError::BadRequest("custom_tool_call missing input".to_owned())
            })?;
            messages.push(Message {
                role: "assistant".to_owned(),
                content: vec![ContentBlock::ToolUse {
                    id: call_id.to_owned(),
                    name: upstream_client_tool_name(name, use_mcp_bridge_names),
                    input: json!({"input": input}),
                }],
            });
        }
        "tool_search_call" => {
            let execution = item
                .get("execution")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    GatewayError::BadRequest("tool_search_call missing execution".to_owned())
                })?;
            if execution == "server" {
                return Ok(());
            }
            if execution != "client" {
                return Err(GatewayError::BadRequest(format!(
                    "unsupported tool_search_call execution: {execution}"
                )));
            }
            let call_id = item.get("call_id").and_then(Value::as_str).ok_or_else(|| {
                GatewayError::BadRequest("tool_search_call missing call_id".to_owned())
            })?;
            let arguments = item
                .get("arguments")
                .filter(|arguments| arguments.is_object())
                .ok_or_else(|| {
                    GatewayError::BadRequest(
                        "tool_search_call arguments must be an object".to_owned(),
                    )
                })?;
            messages.push(Message {
                role: "assistant".to_owned(),
                content: vec![ContentBlock::ToolUse {
                    id: call_id.to_owned(),
                    name: upstream_client_tool_name("tool_search", use_mcp_bridge_names),
                    input: arguments.clone(),
                }],
            });
        }
        "tool_search_output" => {
            let execution = item
                .get("execution")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    GatewayError::BadRequest("tool_search_output missing execution".to_owned())
                })?;
            if execution == "server" {
                return Ok(());
            }
            if execution != "client" {
                return Err(GatewayError::BadRequest(format!(
                    "unsupported tool_search_output execution: {execution}"
                )));
            }
            let call_id = item.get("call_id").and_then(Value::as_str).ok_or_else(|| {
                GatewayError::BadRequest("tool_search_output missing call_id".to_owned())
            })?;
            let tools = item.get("tools").and_then(Value::as_array).ok_or_else(|| {
                GatewayError::BadRequest("tool_search_output missing tools".to_owned())
            })?;
            messages.push(Message {
                role: "user".to_owned(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: call_id.to_owned(),
                    content: Value::String(serde_json::to_string(tools)?),
                }],
            });
        }
        "reasoning" => append_anthropic_reasoning(
            item,
            messages,
            replay_model,
            allow_unsigned_thinking_replay,
        )?,
        "configuration_update"
        | "compaction_trigger"
        | "web_search_call"
        | "image_generation_call"
        | "additional_tools" => {}
        "agent_message" => messages.push(Message {
            role: "user".to_owned(),
            content: vec![ContentBlock::Text {
                text: agent_message_text(item)?,
            }],
        }),
        other => {
            return Err(GatewayError::BadRequest(format!(
                "unsupported input item type: {other}"
            )));
        }
    }
    Ok(())
}

fn append_anthropic_reasoning(
    item: &Value,
    messages: &mut Vec<Message>,
    replay_model: Option<&str>,
    allow_unsigned_thinking_replay: bool,
) -> Result<(), GatewayError> {
    let Some(encrypted_content) = item.get("encrypted_content").and_then(Value::as_str) else {
        return Ok(());
    };
    if let Some(payload) = encrypted_content.strip_prefix(ANTHROPIC_THINKING_PREFIX) {
        let block: ContentBlock = serde_json::from_str(payload).map_err(|_| {
            GatewayError::BadRequest("invalid Anthropic thinking payload".to_owned())
        })?;
        if !matches!(
            block,
            ContentBlock::Thinking {
                signature: Some(_),
                ..
            } | ContentBlock::RedactedThinking { .. }
        ) {
            return Err(GatewayError::BadRequest(
                "invalid Anthropic thinking payload".to_owned(),
            ));
        }
        messages.push(Message {
            role: "assistant".to_owned(),
            content: vec![block],
        });
    } else if let Some(payload) = encrypted_content.strip_prefix(ANTHROPIC_UNSIGNED_THINKING_PREFIX)
    {
        let block: ContentBlock = serde_json::from_str(payload).map_err(|_| {
            GatewayError::BadRequest("invalid Anthropic unsigned thinking payload".to_owned())
        })?;
        if !matches!(
            block,
            ContentBlock::Thinking {
                signature: None,
                ..
            }
        ) {
            return Err(GatewayError::BadRequest(
                "invalid Anthropic unsigned thinking payload".to_owned(),
            ));
        }
        messages.push(Message {
            role: "assistant".to_owned(),
            content: vec![block],
        });
    } else if let (Some(payload), Some(model)) = (
        encrypted_content.strip_prefix(UNSIGNED_THINKING_REPLAY_PREFIX),
        allow_unsigned_thinking_replay
            .then_some(replay_model)
            .flatten(),
    ) {
        let state: Value = serde_json::from_str(payload).map_err(|_| {
            GatewayError::BadRequest("invalid unsigned thinking replay payload".to_owned())
        })?;
        if state.get("model").and_then(Value::as_str) == Some(model) {
            let thinking = state
                .get("thinking")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    GatewayError::BadRequest("invalid unsigned thinking replay payload".to_owned())
                })?;
            messages.push(Message {
                role: "assistant".to_owned(),
                content: vec![ContentBlock::Thinking {
                    thinking: thinking.to_owned(),
                    signature: None,
                }],
            });
        }
    }
    Ok(())
}

pub(crate) fn encode_anthropic_thinking(thinking: &str, signature: &str) -> String {
    let payload = serde_json::to_string(&ContentBlock::Thinking {
        thinking: thinking.to_owned(),
        signature: Some(signature.to_owned()),
    })
    .expect("Anthropic thinking block is serializable");
    format!("{ANTHROPIC_THINKING_PREFIX}{payload}")
}

pub(crate) fn encode_anthropic_unsigned_thinking(thinking: &str) -> String {
    let payload = json!({"type":"thinking","thinking":thinking}).to_string();
    format!("{ANTHROPIC_UNSIGNED_THINKING_PREFIX}{payload}")
}

pub(crate) fn encode_unsigned_thinking_replay(model: &str, thinking: &str) -> String {
    let payload = json!({"model": model, "thinking": thinking});
    format!("{UNSIGNED_THINKING_REPLAY_PREFIX}{payload}")
}

pub(crate) fn encode_anthropic_redacted_thinking(data: &str) -> String {
    let block = ContentBlock::RedactedThinking {
        data: data.to_owned(),
    };
    let payload = serde_json::to_string(&block).expect("redacted thinking block is serializable");
    format!("{ANTHROPIC_THINKING_PREFIX}{payload}")
}

pub(crate) fn agent_message_text(item: &Value) -> Result<String, GatewayError> {
    let author = item
        .get("author")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("agent_message missing author".to_owned()))?;
    let recipient = item
        .get("recipient")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("agent_message missing recipient".to_owned()))?;
    let content = item
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| GatewayError::BadRequest("agent_message missing content".to_owned()))?;
    let mut text_parts = Vec::with_capacity(content.len());
    for part in content {
        match part.get("type").and_then(Value::as_str) {
            Some("input_text") => {
                text_parts.push(
                    part.get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            GatewayError::BadRequest(
                                "agent_message input_text missing text".to_owned(),
                            )
                        })?
                        .to_owned(),
                );
            }
            Some("encrypted_content") => {
                return Err(GatewayError::BadRequest(
                    "encrypted agent messages cannot be delivered through a plaintext protocol; start a new conversation with plaintext collaboration".to_owned(),
                ));
            }
            Some(other) => {
                return Err(GatewayError::BadRequest(format!(
                    "unsupported agent_message content type: {other}"
                )));
            }
            None => {
                return Err(GatewayError::BadRequest(
                    "agent_message content missing type".to_owned(),
                ));
            }
        }
    }
    if text_parts.is_empty() {
        return Err(GatewayError::BadRequest(
            "agent_message has no plaintext content".to_owned(),
        ));
    }
    Ok(format!(
        "[Agent message from {author} to {recipient}]\n{}",
        text_parts.join("\n")
    ))
}

pub(super) fn convert_content(
    content: Option<&Value>,
    role: &str,
) -> Result<Vec<ContentBlock>, GatewayError> {
    match content {
        Some(Value::String(text)) => Ok(vec![ContentBlock::Text { text: text.clone() }]),
        Some(Value::Array(parts)) => {
            let mut blocks = Vec::new();
            for part in parts {
                let part_type = part.get("type").and_then(Value::as_str).ok_or_else(|| {
                    GatewayError::BadRequest("message content part missing type".to_owned())
                })?;
                match part_type {
                    "input_text" | "output_text" | "text" => {
                        let text = part.get("text").and_then(Value::as_str).ok_or_else(|| {
                            GatewayError::BadRequest(format!("{part_type} missing text"))
                        })?;
                        blocks.push(ContentBlock::Text {
                            text: text.to_owned(),
                        });
                    }
                    "input_image" => blocks.push(convert_image_part(part)?),
                    other => {
                        return Err(GatewayError::BadRequest(format!(
                            "unsupported content part type for {role}: {other}"
                        )));
                    }
                }
            }
            Ok(blocks)
        }
        Some(_) => Err(GatewayError::BadRequest(
            "message content must be a string or array".to_owned(),
        )),
        None => Err(GatewayError::BadRequest(
            "message missing content".to_owned(),
        )),
    }
}

pub(super) fn convert_image_part(part: &Value) -> Result<ContentBlock, GatewayError> {
    let image_url = part
        .get("image_url")
        .and_then(|value| {
            value
                .as_str()
                .or_else(|| value.get("url").and_then(Value::as_str))
        })
        .ok_or_else(|| GatewayError::BadRequest("input_image missing image_url".to_owned()))?;
    if let Some(data_url) = image_url.strip_prefix("data:") {
        let (media_type, data) = data_url.split_once(";base64,").ok_or_else(|| {
            GatewayError::BadRequest("input_image data URL must be base64".to_owned())
        })?;
        return Ok(ContentBlock::Image {
            source: json!({"type": "base64", "media_type": media_type, "data": data}),
        });
    }
    Ok(ContentBlock::Image {
        source: json!({"type": "url", "url": image_url}),
    })
}

pub(super) fn merge_consecutive_messages(messages: &mut Vec<Message>) {
    let mut merged: Vec<Message> = Vec::with_capacity(messages.len());
    for message in messages.drain(..) {
        if let Some(last) = merged.last_mut()
            && last.role == message.role
        {
            last.content.extend(message.content);
            continue;
        }
        merged.push(message);
    }
    let mut previous_assistant = None;
    for message in &mut merged {
        if message.role == "assistant" {
            // Hidden context-tool rounds leave thinking/text/thinking behind.
            // Keep the signed blocks intact and contiguous when replay merges
            // those rounds; stable sorting preserves both groups' order.
            message.content.sort_by_key(|block| {
                !matches!(
                    block,
                    ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
                )
            });
            previous_assistant = Some(message.content.as_slice());
        } else if let Some(assistant) = previous_assistant.take()
            && message.role == "user"
        {
            order_tool_result_prefix(assistant, &mut message.content);
        }
    }
    *messages = merged;
}

fn order_tool_result_prefix(assistant: &[ContentBlock], user: &mut [ContentBlock]) {
    let is_result = |block: &ContentBlock| matches!(block, ContentBlock::ToolResult { .. });
    if !user
        .iter()
        .skip_while(|block| is_result(block))
        .any(is_result)
    {
        return;
    }

    // Messages requires a contiguous result prefix even when Codex inserts a
    // developer notice between the Responses outputs. Only reorder a complete
    // batch from the immediately preceding assistant, never borrow or invent
    // a missing result. Keep the relative order within each group.
    let mut pending = HashSet::new();
    for block in assistant {
        if let ContentBlock::ToolUse { id, .. } = block
            && !pending.insert(id.as_str())
        {
            return;
        }
    }
    for block in user.iter() {
        if let ContentBlock::ToolResult { tool_use_id, .. } = block
            && !pending.remove(tool_use_id.as_str())
        {
            return;
        }
    }
    if pending.is_empty() {
        user.sort_by_key(|block| !is_result(block));
    }
}

pub(crate) fn tool_output_for_anthropic(output: Option<&Value>) -> Result<Value, GatewayError> {
    match output {
        Some(Value::String(output)) => Ok(Value::String(output.clone())),
        Some(Value::Array(items)) => {
            let mut content = Vec::with_capacity(items.len());
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("input_text") => {
                        let text = item.get("text").and_then(Value::as_str).ok_or_else(|| {
                            GatewayError::BadRequest(
                                "tool output input_text missing text".to_owned(),
                            )
                        })?;
                        content.push(json!({"type":"text","text":text}));
                    }
                    Some("input_image") => {
                        content.push(serde_json::to_value(convert_image_part(item)?)?);
                    }
                    Some("encrypted_content") => {
                        return Err(GatewayError::BadRequest(
                            "encrypted tool output cannot be forwarded to a custom upstream"
                                .to_owned(),
                        ));
                    }
                    Some(other) => {
                        return Err(GatewayError::BadRequest(format!(
                            "unsupported tool output content type: {other}"
                        )));
                    }
                    None => {
                        return Err(GatewayError::BadRequest(
                            "tool output content item missing type".to_owned(),
                        ));
                    }
                }
            }
            Ok(Value::Array(content))
        }
        Some(Value::Null) | None => Err(GatewayError::BadRequest(
            "tool call output is missing".to_owned(),
        )),
        Some(_) => Err(GatewayError::BadRequest(
            "tool call output must be a string or content array".to_owned(),
        )),
    }
}

/// Move media out of `tool_result.content` and into the enclosing user turn,
/// after the last tool result.
///
/// Anthropic-compatible upstreams disagree about what `tool_result.content`
/// may carry. The Messages API accepts image and document blocks there, while
/// stricter proxies model the content as text only and reject the rest with a
/// validation error such as `content.0.tool_result.content.1.image.source:
/// Extra inputs are not permitted`. Raising the media to the surrounding user
/// message is valid for every one of them, but the media must follow *all*
/// `tool_result` blocks. Anthropic requires those blocks to be a contiguous
/// prefix of the user content; inserting media after the block that produced it
/// splits the prefix when a turn has parallel tool results, and the later
/// `tool_use` then looks unanswered.
pub(crate) fn hoist_tool_result_media(body: &mut Value) {
    const PLACEHOLDER: &str = "(the tool attached media; it follows in this turn)";
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut hoisted: Vec<Value> = Vec::new();
        let mut last_tool_result = None;
        for (index, block) in blocks.iter_mut().enumerate() {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            last_tool_result = Some(index);
            let Some(content) = block.get_mut("content").and_then(Value::as_array_mut) else {
                continue;
            };
            let before = hoisted.len();
            let mut kept = Vec::with_capacity(content.len());
            for part in content.drain(..) {
                if matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("image" | "document")
                ) {
                    hoisted.push(part);
                } else {
                    kept.push(part);
                }
            }
            *content = kept;
            if hoisted.len() == before {
                continue;
            }
            if content.is_empty() {
                content.push(json!({"type": "text", "text": PLACEHOLDER}));
            }
        }
        if hoisted.is_empty() {
            continue;
        }
        let Some(index) = last_tool_result else {
            continue;
        };
        let tail = blocks.split_off(index + 1);
        blocks.extend(hoisted);
        blocks.extend(tail);
    }
}
