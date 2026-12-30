use super::browser_completion::BrowserCompletion;
use super::state::{AssistantMessagePhase, MapperState, ThinkingBlock, ToolBlock, ToolBlockKind};
use super::*;
use crate::protocol::convert::{
    encode_anthropic_redacted_thinking, encode_anthropic_thinking, encode_unsigned_thinking_replay,
};

pub fn map_anthropic_sse<S, E>(
    upstream: S,
    original_request: Value,
    tool_names: ToolNameMap,
) -> impl Stream<Item = Result<Bytes, Infallible>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display,
{
    let browser_completion = super::browser_completion_convention(&original_request, &tool_names);
    map_anthropic_sse_with_image_routes(
        upstream,
        original_request,
        tool_names,
        None,
        false,
        None,
        browser_completion,
    )
}

pub(crate) fn map_anthropic_sse_with_image_routes<S, E>(
    upstream: S,
    original_request: Value,
    tool_names: ToolNameMap,
    image_routes: Option<ImageRouteRegistry>,
    unsigned_thinking_replay: bool,
    attempt_metadata: Option<UpstreamAttemptMetadata>,
    browser_completion: bool,
) -> impl Stream<Item = Result<Bytes, Infallible>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display,
{
    stream! {
        let replay_model = original_request
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut state = MapperState::new(original_request, tool_names, attempt_metadata);
        let mut browser = BrowserCompletion::new(browser_completion && !state.native_messages);
        for event in state.begin_stream() {
            yield Ok(event);
        }

        let mut decoder = SseDecoder::default();
        tokio::pin!(upstream);
        let mut pending = Vec::new();
        let mut finished = false;
        while let Some(chunk) = upstream.next().await {
            let bytes = match chunk {
                Ok(bytes) => bytes,
                Err(err) => {
                    pending.extend(browser.flush(&mut state));
                    pending.extend(state.finish_text(state.fallback_text_phase()));
                    if let Some(combined) = coalesce_events(&mut pending) {
                        yield Ok(combined);
                    }
                    if let Some(failed) = state.emit_failed(err.to_string()) {
                        yield Ok(failed);
                    }
                    return;
                }
            };
            for event in decoder.push(&bytes) {
                let parsed = if state.native_messages {
                    serde_json::from_str::<Value>(&event.data)
                } else {
                    anthropic_event_data(&event)
                };
                let data = match parsed {
                    Ok(data) => data,
                    Err(_) if event.data == "[DONE]" => continue,
                    Err(_) => {
                        pending.push(encode_raw_event("response.warning", &json!({"type":"response.warning","warning":"invalid upstream SSE JSON"}).to_string()));
                        continue;
                    }
                };
                if (data["type"] == "message_delta" && data.pointer("/delta/stop_reason").is_some_and(Value::is_string)) || data["type"] == "error" {
                    pending.extend(browser.flush(&mut state));
                }
                finished |= data["type"] == "message_delta" && data.pointer("/delta/stop_reason").is_some_and(Value::is_string);
                match handle_anthropic_event(
                    &mut state,
                    &mut browser,
                    &data,
                    unsigned_thinking_replay,
                    replay_model.as_deref(),
                ) {
                    Ok(events) => pending.extend(events),
                    Err(err) => {
                        pending.extend(browser.flush(&mut state));
                        pending.extend(state.finish_text(state.fallback_text_phase()));
                        if let Some(combined) = coalesce_events(&mut pending) {
                            yield Ok(combined);
                        }
                        if let Some(failed) = state.emit_failed(err) {
                            yield Ok(failed);
                        }
                        return;
                    }
                }
                if state.is_terminal() {
                    if let Some(combined) = coalesce_events(&mut pending) {
                        yield Ok(combined);
                    }
                    return;
                }
                if data.get("type").and_then(Value::as_str) == Some("message_stop") {
                    pending.extend(browser.flush(&mut state));
                    if let Some(events) = browser.end_turn(&mut state) {
                        pending.extend(events);
                    } else {
                        pending.extend(state.finalize_anthropic(image_routes.as_ref()));
                    }
                    if let Some(combined) = coalesce_events(&mut pending) {
                        yield Ok(combined);
                    }
                    return;
                }
            }
            if let Some(combined) = coalesce_events(&mut pending) {
                yield Ok(combined);
            }
        }
        pending.extend(browser.flush(&mut state));
        if !decoder.remaining().is_empty() || !finished {
            pending.extend(state.finish_text(state.fallback_text_phase()));
            if let Some(combined) = coalesce_events(&mut pending) { yield Ok(combined); }
            if let Some(failed) = state.emit_failed("Anthropic stream ended before a stop reason or message_stop") {
                yield Ok(failed);
            }
            return;
        }
        if let Some(events) = browser.end_turn(&mut state) {
            pending.extend(events);
        } else {
            pending.extend(state.finalize_anthropic(image_routes.as_ref()));
        }
        if let Some(combined) = coalesce_events(&mut pending) {
            yield Ok(combined);
        }
    }
}

pub(crate) fn anthropic_error_name(event: &crate::protocol::sse::SseEvent) -> bool {
    matches!(event.event.as_deref(), Some("error" | "response.failed"))
}

/// A relay may signal failure only by SSE name or use a Responses error
/// envelope on a Messages endpoint. Never turn it into success at a later
/// message_stop. Normalize the diagnostic before either logging or metering.
pub(crate) fn anthropic_event_data(
    event: &crate::protocol::sse::SseEvent,
) -> Result<Value, serde_json::Error> {
    let parsed = serde_json::from_str::<Value>(&event.data);
    let value = parsed.as_ref().ok();
    let kind = value.and_then(|v| v["type"].as_str());
    let standard = kind == Some("error");
    if standard
        || anthropic_error_name(event)
        || kind == Some("response.failed")
        || (kind.is_none()
            && value.is_some_and(|v| matches!(&v["error"], Value::Object(_) | Value::String(_))))
    {
        // The failure itself may carry the final model and counters. Keep
        // those fields for metering, but suppress the foreign diagnostic.
        let mut failure = parsed
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        // Only a standard error.message can supply a public description.
        // Keep plain language such as "Overloaded", excluding addresses,
        // paths, identifiers and control characters even without a URL scheme.
        let message = failure
            .pointer("/error/message")
            .and_then(Value::as_str)
            .filter(|message| standard && !message.trim().is_empty())
            .map(crate::protocol::sse::public_stream_message)
            .filter(|message| {
                message
                    .trim_end_matches('.')
                    .chars()
                    .all(|c| c.is_alphabetic() || c == ' ')
            })
            .unwrap_or("upstream stream error");
        failure["error"] = json!({"message":message});
        failure["type"] = json!("error");
        return Ok(failure);
    }
    parsed
}

/// A translated reply may exhaust its context window before the output limit.
/// The downstream mapper and upstream metering end at this same delta.
pub(crate) fn anthropic_output_truncated(data: &Value) -> bool {
    data["type"] == "message_delta"
        && matches!(
            data["delta"]["stop_reason"].as_str(),
            Some("max_tokens" | "model_context_window_exceeded")
        )
}

fn handle_anthropic_event(
    state: &mut MapperState,
    browser: &mut BrowserCompletion,
    data: &Value,
    unsigned_thinking_replay: bool,
    replay_model: Option<&str>,
) -> Result<Vec<Bytes>, String> {
    match data.get("type").and_then(Value::as_str) {
        Some("message_start") => {
            state.note_reported_model(data.pointer("/message/model").and_then(Value::as_str));
            if state.native_messages {
                state.native_id = data
                    .pointer("/message/id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                state.native_usage = data
                    .pointer("/message/usage")
                    .filter(|usage| usage.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
            }
            if let Some(usage) = data.pointer("/message/usage") {
                update_anthropic_input_usage(state, usage);
                state.usage.output_tokens = usage.get("output_tokens").and_then(Value::as_u64);
            }
            if state.native_messages {
                Ok(vec![encode_raw_event(
                    "response.native_message_start",
                    &json!({"type":"response.native_message_start", "message":data.get("message")})
                        .to_string(),
                )])
            } else {
                Ok(Vec::new())
            }
        }
        Some("content_block_start") => {
            if state.native_messages
                && data
                    .pointer("/content_block/type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind == "server_tool_use" || kind.ends_with("_tool_result"))
            {
                return Err(
                    "native server tool output is unsupported in a context-managed stream"
                        .to_owned(),
                );
            }
            let index = data
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| "content_block_start missing index".to_owned())?;
            let mut prefix = browser.start(state, index, &data["content_block"]);
            let events: Result<Vec<Bytes>, String> = match data
                .pointer("/content_block/type")
                .and_then(Value::as_str)
            {
                Some("text") => {
                    if state.native_messages {
                        Ok(state.start_text())
                    } else {
                        Ok(state.start_anthropic_text(index))
                    }
                }
                Some("thinking") => {
                    let mut events = state.finish_text(AssistantMessagePhase::Commentary);
                    let output_index = state.output.len();
                    let item_id = format!("rs_{}", Uuid::new_v4().simple());
                    state.thinking.insert(
                        index,
                        ThinkingBlock {
                            output_index,
                            item_id: item_id.clone(),
                            thinking: data
                                .pointer("/content_block/thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            signature: data
                                .pointer("/content_block/signature")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        },
                    );
                    events.push(
                        encode_event(
                            "response.output_item.added",
                            &json!({"type":"response.output_item.added","output_index":output_index,"item":{"id":item_id,"type":"reasoning","status":"in_progress","summary":[]}}),
                        )
                        .unwrap(),
                    );
                    events.push(
                        encode_event(
                            "response.reasoning_summary_part.added",
                            &json!({"type":"response.reasoning_summary_part.added","item_id":item_id,"output_index":output_index,"summary_index":0,"part":{"type":"summary_text","text":""}}),
                        )
                        .unwrap(),
                    );
                    Ok(events)
                }
                Some("redacted_thinking") => {
                    let mut events = state.finish_text(AssistantMessagePhase::Commentary);
                    let output_index = state.output.len();
                    let item_id = format!("rs_{}", Uuid::new_v4().simple());
                    let data = data
                        .pointer("/content_block/data")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "redacted_thinking missing data".to_owned())?;
                    let encrypted_content = encode_anthropic_redacted_thinking(data);
                    let item = json!({
                        "id": item_id,
                        "type": "reasoning",
                        "status": "completed",
                        "summary": [],
                        "encrypted_content": encrypted_content
                    });
                    state.output.push(item.clone());
                    events.push(
                        encode_event(
                            "response.output_item.added",
                            &json!({"type":"response.output_item.added","output_index":output_index,"item":item}),
                        )
                        .unwrap(),
                    );
                    events.push(
                        encode_event(
                            "response.output_item.done",
                            &json!({"type":"response.output_item.done","output_index":output_index,"item":item}),
                        )
                        .unwrap(),
                    );
                    Ok(events)
                }
                Some("tool_use") => {
                    let id = data
                        .pointer("/content_block/id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let name = data
                        .pointer("/content_block/name")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let input_json = data
                        .pointer("/content_block/input")
                        .filter(|value| !value.is_null())
                        .map(Value::to_string)
                        .unwrap_or_default();
                    if state.tools.contains_key(&index) {
                        return Err(format!("duplicate tool call index: {index}"));
                    }
                    state.tools.insert(
                        index,
                        ToolBlock {
                            id,
                            name,
                            start_input_json: input_json,
                            delta_input_json: String::new(),
                            kind: ToolBlockKind::Function,
                        },
                    );
                    Ok(state.finish_text(AssistantMessagePhase::Commentary))
                }
                Some("server_tool_use") => {
                    let content_block = data
                        .get("content_block")
                        .ok_or_else(|| "server_tool_use missing content_block".to_owned())?;
                    let mut events = state.prepare_web_search_text(
                        index,
                        content_block.get("name").and_then(Value::as_str),
                    );
                    events.extend(
                        state.start_web_search(
                            index,
                            content_block
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            content_block
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            content_block
                                .get("input")
                                .filter(|input| !input.is_null())
                                .map(Value::to_string)
                                .unwrap_or_default(),
                        )?,
                    );
                    Ok(events)
                }
                Some("web_search_tool_result") => {
                    let content_block = data
                        .get("content_block")
                        .ok_or_else(|| "web_search result missing content_block".to_owned())?;
                    let mut events = state.finish_text(AssistantMessagePhase::Commentary);
                    events.extend(state.finish_web_search_result(index, content_block)?);
                    Ok(events)
                }
                _ => Ok(Vec::new()),
            };
            prefix.extend(events?);
            Ok(prefix)
        }
        Some("content_block_delta") => {
            let index = data
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| "content_block_delta missing index".to_owned())?;
            match data.pointer("/delta/type").and_then(Value::as_str) {
                Some("text_delta") => {
                    let delta = data
                        .pointer("/delta/text")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    Ok(browser.delta(state, index, delta))
                }
                Some("input_json_delta") => {
                    let partial = data
                        .pointer("/delta/partial_json")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "input_json_delta missing partial_json".to_owned())?;
                    let tool = state.tools.get_mut(&index).ok_or_else(|| {
                        format!("input_json_delta references unknown tool index: {index}")
                    })?;
                    tool.delta_input_json.push_str(partial);
                    Ok(Vec::new())
                }
                Some("thinking_delta") => {
                    #[derive(serde::Serialize)]
                    struct ReasoningSummaryDeltaEvent<'a> {
                        #[serde(rename = "type")]
                        kind: &'static str,
                        item_id: &'a str,
                        output_index: usize,
                        summary_index: usize,
                        delta: &'a str,
                    }
                    let delta = data
                        .pointer("/delta/thinking")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let (item_id, output_index) = {
                        let block = state
                            .thinking
                            .get_mut(&index)
                            .ok_or_else(|| "thinking_delta without thinking block".to_owned())?;
                        block.thinking.push_str(delta);
                        (block.item_id.clone(), block.output_index)
                    };
                    let mut out = Vec::with_capacity(1);
                    if let Ok(encoded) = encode_event(
                        "response.reasoning_summary_text.delta",
                        &ReasoningSummaryDeltaEvent {
                            kind: "response.reasoning_summary_text.delta",
                            item_id: &item_id,
                            output_index,
                            summary_index: 0,
                            delta,
                        },
                    ) {
                        out.push(encoded);
                    }
                    Ok(out)
                }
                Some("signature_delta") => {
                    let delta = data
                        .pointer("/delta/signature")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let block = state
                        .thinking
                        .get_mut(&index)
                        .ok_or_else(|| "signature_delta without thinking block".to_owned())?;
                    block
                        .signature
                        .get_or_insert_with(String::new)
                        .push_str(delta);
                    Ok(Vec::new())
                }
                _ => Ok(Vec::new()),
            }
        }
        Some("content_block_stop") => {
            let index = data
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| "content_block_stop missing index".to_owned())?;
            state.stop_anthropic_text(index);
            if state.ignored_web_search_result_indexes.remove(&index) {
                return Ok(Vec::new());
            }
            let browser_events = browser.stop(state, index);
            if !browser_events.is_empty() {
                return Ok(browser_events);
            }
            if let Some(block) = state.thinking.remove(&index) {
                let encrypted_content = block
                    .signature
                    .as_deref()
                    .filter(|signature| !signature.is_empty())
                    .map(|signature| encode_anthropic_thinking(&block.thinking, signature))
                    .or_else(|| {
                        replay_model
                            .filter(|_| unsigned_thinking_replay)
                            .map(|model| encode_unsigned_thinking_replay(model, &block.thinking))
                    });
                let item = json!({
                    "id": block.item_id,
                    "type": "reasoning",
                    "status": "completed",
                    "summary": [{"type": "summary_text", "text": block.thinking}],
                    "encrypted_content": encrypted_content
                });
                state.output.push(item.clone());
                Ok(vec![
                    encode_event(
                        "response.reasoning_summary_text.done",
                        &json!({"type":"response.reasoning_summary_text.done",
                            "item_id": block.item_id,
                            "output_index": block.output_index,
                            "summary_index": 0,
                            "text": block.thinking
                        }),
                    )
                    .unwrap(),
                    encode_event(
                        "response.reasoning_summary_part.done",
                        &json!({"type":"response.reasoning_summary_part.done","item_id":block.item_id,"output_index":block.output_index,"summary_index":0,"part":{"type":"summary_text","text":block.thinking}}),
                    )
                    .unwrap(),
                    encode_event(
                        "response.output_item.done",
                        &json!({"type":"response.output_item.done",
                            "output_index": block.output_index,
                            "item": item
                        }),
                    )
                    .unwrap(),
                ])
            } else if state
                .tools
                .get(&index)
                .is_some_and(|tool| matches!(&tool.kind, ToolBlockKind::WebSearch))
            {
                state.finish_tool(index, None)
            } else {
                Ok(Vec::new())
            }
        }
        Some("message_delta") => {
            if state.native_messages {
                state.native_delta = data.get("delta").cloned().unwrap_or(Value::Null);
                if let (Some(target), Some(source)) = (
                    state.native_usage.as_object_mut(),
                    data.get("usage").and_then(Value::as_object),
                ) {
                    target.extend(source.clone());
                }
            }
            let stop_reason = data.pointer("/delta/stop_reason").and_then(Value::as_str);
            if stop_reason == Some("pause_turn") && !state.native_messages {
                return Err(
                    "Anthropic returned pause_turn; automatic server-tool continuation is unsupported"
                        .to_owned(),
                );
            }
            if let Some(usage) = data.get("usage") {
                update_anthropic_input_usage(state, usage);
            }
            if let Some(output_tokens) =
                data.pointer("/usage/output_tokens").and_then(Value::as_u64)
            {
                state.usage.output_tokens = Some(output_tokens);
            }
            // Native Messages exposes the provider stop reason verbatim.
            if !state.native_messages && anthropic_output_truncated(data) {
                return Ok(state.finalize_chat_incomplete("max_output_tokens"));
            }
            // A stop reason is not the end of the stream. Wait for
            // message_stop or trusted EOF so later usage/error frames win.
            if stop_reason.is_some_and(|reason| reason != "tool_use") {
                let mut events = state.fold_caption_into_text();
                if browser.needs_answer(state) {
                    return Ok(events);
                }
                events.extend(state.finish_text(AssistantMessagePhase::FinalAnswer));
                return Ok(events);
            }
            match stop_reason {
                Some("tool_use") => Ok(state.finish_text(AssistantMessagePhase::Commentary)),
                _ => Ok(Vec::new()),
            }
        }
        Some("error") => {
            let mut events = state.finish_text(state.fallback_text_phase());
            if let Some(failed) = state.emit_failed(
                data.pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream stream error"),
            ) {
                events.push(failed);
            }
            Ok(events)
        }
        _ => Ok(Vec::new()),
    }
}

fn update_anthropic_input_usage(state: &mut MapperState, usage: &Value) {
    let input_tokens = usage.get("input_tokens").and_then(Value::as_u64);
    state.usage.input_reported |= input_tokens.is_some();
    let cache_read_tokens = usage.get("cache_read_input_tokens").and_then(Value::as_u64);
    let cache_creation_tokens = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64);
    if input_tokens.is_none() && cache_read_tokens.is_none() && cache_creation_tokens.is_none() {
        return;
    }

    let uncached = state
        .usage
        .input_tokens
        .unwrap_or(0)
        .saturating_sub(state.usage.cached_tokens.unwrap_or(0))
        .saturating_sub(state.usage.cache_creation_tokens.unwrap_or(0));
    state.usage.cached_tokens = cache_read_tokens.or(state.usage.cached_tokens);
    state.usage.cache_creation_tokens = cache_creation_tokens.or(state.usage.cache_creation_tokens);
    state.usage.input_tokens = Some(
        input_tokens
            .unwrap_or(uncached)
            .saturating_add(state.usage.cached_tokens.unwrap_or(0))
            .saturating_add(state.usage.cache_creation_tokens.unwrap_or(0)),
    );
}
