use super::state::{AssistantMessagePhase, MapperState};
use super::*;

// After a truncated answer only an optional usage frame is outstanding.
// Allow a separate network packet, not a full inference timeout. Heartbeats
// never renew this single half-second window.
const USAGE_TRAILER_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

pub(crate) fn map_openai_chat_sse<S, E>(
    upstream: S,
    original_request: Value,
    tool_names: ToolNameMap,
    image_routes: Option<ImageRouteRegistry>,
) -> impl Stream<Item = Result<Bytes, Infallible>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display,
{
    map_openai_chat_sse_with_usage(upstream, original_request, tool_names, image_routes, None)
}

pub(crate) fn map_openai_chat_sse_with_usage<S, E>(
    upstream: S,
    original_request: Value,
    tool_names: ToolNameMap,
    image_routes: Option<ImageRouteRegistry>,
    attempt_metadata: Option<UpstreamAttemptMetadata>,
) -> impl Stream<Item = Result<Bytes, Infallible>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display,
{
    stream! {
        let mut state = MapperState::new(original_request, tool_names, attempt_metadata);
        for event in state.begin_stream() {
            yield Ok(event);
        }

        let mut decoder = SseDecoder::default();
        tokio::pin!(upstream);
        let mut pending = Vec::new();
        let mut finished = false;
        let mut incomplete = None;
        'read: loop {
            let next = match incomplete {
                Some((_, deadline)) => {
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::timeout_at(deadline, upstream.next()).await.unwrap_or(None)
                }
                None => upstream.next().await,
            };
            let Some(chunk) = next else { break };
            let bytes = match chunk {
                Ok(bytes) => bytes,
                Err(_) if incomplete.is_some() => break,
                Err(err) => {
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
                if event.data == "[DONE]" {
                    if incomplete.is_some() {
                        break 'read;
                    }
                    pending.extend(state.finalize_chat_completed(image_routes.as_ref()));
                    if let Some(combined) = coalesce_events(&mut pending) {
                        yield Ok(combined);
                    }
                    return;
                }
                let data = match serde_json::from_str::<Value>(&event.data) {
                    Ok(data) => data,
                    Err(_) if incomplete.is_some() => break 'read,
                    Err(error) => {
                        if let Some(combined) = coalesce_events(&mut pending) { yield Ok(combined); }
                        if let Some(failed) = state.emit_failed(format!("invalid upstream SSE JSON: {error}")) {
                            yield Ok(failed);
                        }
                        return;
                    }
                };
                if incomplete.is_some() && !data["choices"].as_array().is_some_and(Vec::is_empty) {
                    break 'read;
                }
                state.note_reported_model(data["model"].as_str());
                if let Some(error) = data.get("error") {
                    if let Some(combined) = coalesce_events(&mut pending) {
                        yield Ok(combined);
                    }
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("OpenAI Chat upstream returned an error");
                    if let Some(failed) = state.emit_failed(message) {
                        yield Ok(failed);
                    }
                    return;
                }
                if let Some(usage) = data.get("usage").filter(|value| !value.is_null()) {
                    if let Some(input) = usage.get("prompt_tokens").and_then(Value::as_u64) {
                        state.usage.input_tokens = Some(input);
                        state.usage.input_reported = true;
                    }
                    if let Some(output) = usage.get("completion_tokens").and_then(Value::as_u64) {
                        state.usage.output_tokens = Some(output);
                    }
                    if let Some(reasoning) = usage
                        .pointer("/completion_tokens_details/reasoning_tokens")
                        .and_then(Value::as_u64)
                    {
                        state.usage.reasoning_tokens = Some(reasoning);
                    }
                    if let Some(cached) = crate::protocol::extract_cached_read_tokens(usage) {
                        state.usage.cached_tokens = Some(cached);
                    }
                    if incomplete.is_some() {
                        break 'read;
                    }
                }
                let Some(choice) = data.get("choices").and_then(Value::as_array).and_then(|choices| choices.first()) else {
                    continue;
                };
                let delta = choice.get("delta").unwrap_or(&Value::Null);
                if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .or_else(|| delta.get("reasoning").and_then(Value::as_str).filter(|text| !text.is_empty()))
                {
                    pending.extend(state.chat_reasoning_delta(reasoning));
                }
                if let Some(text) = delta.get("content").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    pending.extend(state.finish_chat_reasoning());
                    pending.extend(state.text_delta(text));
                }
                if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    pending.extend(state.finish_chat_reasoning());
                    for tool_call in tool_calls {
                        match state.chat_tool_delta(tool_call, image_routes.as_ref()) {
                            Ok(events) => pending.extend(events),
                            Err(error) => {
                                if let Some(combined) = coalesce_events(&mut pending) { yield Ok(combined); }
                                if let Some(failed) = state.emit_failed(error) {
                                    yield Ok(failed);
                                }
                                return;
                            }
                        }
                    }
                }
                match choice.get("finish_reason").and_then(Value::as_str) {
                    Some("tool_calls") => {
                        finished = true;
                        pending.extend(state.finish_text(AssistantMessagePhase::Commentary));
                        match state.finish_chat_tools(image_routes.as_ref()) {
                            Ok(events) => pending.extend(events),
                            Err(err) => {
                                if let Some(combined) = coalesce_events(&mut pending) {
                                    yield Ok(combined);
                                }
                                if let Some(failed) = state.emit_failed(err) {
                                    yield Ok(failed);
                                }
                                return;
                            }
                        }
                    }
                    Some("stop") => {
                        finished = true;
                        pending.extend(state.finish_chat_reasoning());
                        pending.extend(state.finish_text(AssistantMessagePhase::FinalAnswer));
                        if !state.tools.is_empty() {
                            if let Some(combined) = coalesce_events(&mut pending) { yield Ok(combined); }
                            if let Some(failed) = state.emit_failed("Chat stream stopped before tool calls finished") {
                                yield Ok(failed);
                            }
                            return;
                        }
                    }
                    Some(reason @ ("length" | "content_filter")) => {
                        // include_usage may send counters in a final choices:[]
                        // frame. Do not admit any more content after the finish.
                        let reason = if reason == "length" { "max_output_tokens" } else { "content_filter" };
                        incomplete = Some((reason, tokio::time::Instant::now() + USAGE_TRAILER_GRACE));
                        if !data["usage"].is_null() {
                            break 'read;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(combined) = coalesce_events(&mut pending) {
                yield Ok(combined);
            }
        }
        if let Some((reason, _)) = incomplete {
            pending.extend(state.finalize_chat_incomplete(reason));
        } else if !decoder.remaining().is_empty() || !finished {
            if let Some(combined) = coalesce_events(&mut pending) { yield Ok(combined); }
            if let Some(failed) = state.emit_failed("Chat stream ended before a finish reason or [DONE]") {
                yield Ok(failed);
            }
            return;
        } else {
            pending.extend(state.finalize_chat_completed(image_routes.as_ref()));
        }
        if let Some(combined) = coalesce_events(&mut pending) {
            yield Ok(combined);
        }
    }
}
