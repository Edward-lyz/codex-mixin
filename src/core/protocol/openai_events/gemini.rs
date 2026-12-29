use super::state::MapperState;
use super::*;

#[derive(Default)]
struct GroundingState {
    queries: Vec<String>,
    sources: Vec<Value>,
}

pub fn map_gemini_sse<S, E>(
    upstream: S,
    original_request: Value,
    tool_names: ToolNameMap,
) -> impl Stream<Item = Result<Bytes, Infallible>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display,
{
    map_gemini_sse_with_image_routes(upstream, original_request, tool_names, None, None)
}

pub(crate) fn map_gemini_sse_with_image_routes<S, E>(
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
    let model_name = original_request
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    stream! {
        let mut state = MapperState::new(original_request, tool_names, attempt_metadata);
        for event in state.begin_stream() {
            yield Ok(event);
        }

        let mut decoder = SseDecoder::default();
        tokio::pin!(upstream);
        let mut pending = Vec::new();
        let mut last_thought_signature: Option<String> = None;
        let mut finish_reason: Option<String> = None;
        let mut next_tool_index: u64 = 0;
        let mut emitted_tool_ids = HashSet::new();
        let mut grounding = GroundingState::default();
        let mut output_tokens = crate::protocol::gemini::OutputTokens::default();

        let finish_stream = |state: &mut MapperState,
                             pending: &mut Vec<Bytes>,
                             image_routes: Option<&ImageRouteRegistry>,
                             finish_reason: Option<&str>,
                             grounding: &GroundingState|
         -> Result<(), String> {
            if state.is_terminal() {
                return Ok(());
            }
            match finish_reason {
                Some("MAX_TOKENS") => {
                    pending.extend(state.finalize_chat_incomplete("max_output_tokens"));
                    Ok(())
                }
                Some("SAFETY") => {
                    pending.extend(state.finalize_chat_incomplete("content_filter"));
                    Ok(())
                }
                _ => {
                    pending.extend(state.finish_chat_reasoning());
                    let phase = state.fallback_text_phase();
                    pending.extend(state.finish_text(phase));
                    let events = state.finish_chat_tools(image_routes)?;
                    pending.extend(events);
                    for query in &grounding.queries {
                        let index = state.output.len();
                        let item = json!({"type":"web_search_call","id":format!("ws_{}", Uuid::new_v4().simple()),
                            "status":"completed","action":{"type":"search","query":query,"sources":grounding.sources}});
                        let mut added = item.clone();
                        added["status"] = json!("in_progress");
                        pending.push(chat_event("response.output_item.added", json!({"type":"response.output_item.added","output_index":index,"item":added})));
                        pending.push(chat_event("response.web_search_call.completed", json!({"type":"response.web_search_call.completed","output_index":index,"item_id":item["id"]})));
                        pending.push(chat_event("response.output_item.done", json!({"type":"response.output_item.done","output_index":index,"item":item})));
                        state.output.push(item);
                    }
                    if let Some(completed) = state.emit_completed() {
                        pending.push(completed);
                    }
                    Ok(())
                }
            }
        };

        while let Some(chunk) = upstream.next().await {
            let bytes = match chunk {
                Ok(bytes) => bytes,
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
                if event.data.is_empty() {
                    continue;
                }
                // Standard Gemini SSE terminates on stream close, but internal Antigravity
                // gateways or proxies may emit an explicit [DONE] event.
                if event.data == "[DONE]" {
                    if let Err(err) = finish_stream(
                        &mut state,
                        &mut pending,
                        image_routes.as_ref(),
                        finish_reason.as_deref(),
                        &grounding,
                    ) {
                        if let Some(combined) = coalesce_events(&mut pending) {
                            yield Ok(combined);
                        }
                        if let Some(failed) = state.emit_failed(err) {
                            yield Ok(failed);
                        }
                        return;
                    }
                    if let Some(combined) = coalesce_events(&mut pending) {
                        yield Ok(combined);
                    }
                    return;
                }
                let data = match serde_json::from_str::<Value>(&event.data) {
                    Ok(data) => data,
                    Err(error) => {
                        if let Some(combined) = coalesce_events(&mut pending) { yield Ok(combined); }
                        if let Some(failed) = state.emit_failed(format!("invalid upstream SSE JSON: {error}")) {
                            yield Ok(failed);
                        }
                        return;
                    }
                };
                state.note_reported_model(data["modelVersion"].as_str().or_else(|| {
                    data.pointer("/response/modelVersion").and_then(Value::as_str)
                }));
                let error = data.get("error").or_else(|| data.pointer("/response/error"));
                if let Some(error) = error {
                    if let Some(combined) = coalesce_events(&mut pending) {
                        yield Ok(combined);
                    }
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Gemini upstream returned an error");
                    if let Some(failed) = state.emit_failed(message) {
                        yield Ok(failed);
                    }
                    return;
                }
                // Read the envelope and payload in the same order as the
                // ledger. An empty envelope must not hide a reported count.
                for usage in [
                    data.get("usageMetadata"),
                    data.get("response").and_then(|inner| inner.get("usageMetadata")),
                ].into_iter().flatten() {
                    if let Some(prompt) = usage.get("promptTokenCount").and_then(Value::as_u64) {
                        state.usage.input_tokens = Some(prompt);
                        state.usage.input_reported = true;
                    }
                    if let Some(cached) = usage.get("cachedContentTokenCount").and_then(Value::as_u64) {
                        state.usage.cached_tokens = Some(cached);
                    }
                    let (output, thoughts) = output_tokens.observe(usage);
                    state.usage.output_tokens = output.or(state.usage.output_tokens);
                    state.usage.reasoning_tokens = thoughts.or(state.usage.reasoning_tokens);
                }
                if let Some(sig) = data
                    .get("thoughtSignature")
                    .or_else(|| data.get("thought_signature"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    last_thought_signature = Some(sig.to_owned());
                }
                let candidates = data
                    .get("candidates")
                    .or_else(|| data.pointer("/response/candidates"))
                    .and_then(Value::as_array);
                if let Some(candidate) = candidates.and_then(|c| c.first()) {
                    if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str)
                        && !reason.is_empty()
                        && reason != "FINISH_REASON_UNSPECIFIED"
                    {
                        finish_reason = Some(reason.to_owned());
                    }
                    if let Some(sig) = candidate
                        .get("thoughtSignature")
                        .or_else(|| candidate.get("thought_signature"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        last_thought_signature = Some(sig.to_owned());
                    }
                    if let Some(parts) = candidate.pointer("/content/parts").and_then(Value::as_array) {
                        for part in parts {
                            if let Some(sig) = part
                                .get("thoughtSignature")
                                .or_else(|| part.get("thought_signature"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                last_thought_signature = Some(sig.to_owned());
                            }
                            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                                if let Some(thought) = part.get("text").and_then(Value::as_str)
                                    && !thought.is_empty()
                                {
                                    pending.extend(state.chat_reasoning_delta(thought));
                                }
                            } else if let Some(text) = part.get("text").and_then(Value::as_str)
                                && !text.is_empty()
                            {
                                pending.extend(state.finish_chat_reasoning());
                                pending.extend(state.text_delta(text));
                            }
                        }

                        if let Some(metadata) = candidate.get("groundingMetadata")
                            && let Err(error) = add_grounding(&mut state, &mut grounding, &mut pending, metadata)
                        {
                            if let Some(combined) = coalesce_events(&mut pending) { yield Ok(combined); }
                            if let Some(failed) = state.emit_failed(error) {
                                yield Ok(failed);
                            }
                            return;
                        }

                        let mut chunk_func_calls: Vec<(&Value, String, String)> = Vec::new();
                        for part in parts {
                            let Some(func_call) = part.get("functionCall") else {
                                continue;
                            };
                            let Some(name) = func_call
                                .get("name")
                                .and_then(Value::as_str)
                                .filter(|name| !name.trim().is_empty())
                            else {
                                if let Some(combined) = coalesce_events(&mut pending) {
                                    yield Ok(combined);
                                }
                                if let Some(failed) = state.emit_failed(
                                    "Gemini upstream functionCall missing name".to_owned(),
                                ) {
                                    yield Ok(failed);
                                }
                                return;
                            };
                            let args = func_call.get("args").cloned().unwrap_or(json!({}));
                            let (name, args) = match dispatched_loaded_tool(&state.tool_names, name, args) {
                                Ok(converted) => converted,
                                Err(error) => {
                                    if let Some(combined) = coalesce_events(&mut pending) {
                                        yield Ok(combined);
                                    }
                                    if let Some(failed) = state.emit_failed(error) {
                                        yield Ok(failed);
                                    }
                                    return;
                                }
                            };
                            chunk_func_calls.push((part, name, args.to_string()));
                        }

                        if !chunk_func_calls.is_empty() {
                            pending.extend(state.finish_chat_reasoning());
                            for (part, name, args_str) in chunk_func_calls {
                                let func_call = &part["functionCall"];
                                let upstream_id = func_call
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .filter(|id| !id.trim().is_empty());
                                // Equal arguments do not identify a call. Without an upstream
                                // ID, each part is a separate invocation.
                                if let Some(id) = upstream_id
                                    && !emitted_tool_ids.insert(id.to_owned())
                                {
                                    continue;
                                }
                                let tool_index = next_tool_index;
                                next_tool_index += 1;

                                let sig = part
                                    .get("thoughtSignature")
                                    .or_else(|| part.get("thought_signature"))
                                    .and_then(Value::as_str)
                                    .or(last_thought_signature.as_deref());
                                let base_id = upstream_id
                                    .map(ToOwned::to_owned)
                                    .unwrap_or_else(|| {
                                        if tool_index == 0 {
                                            format!("call_{name}")
                                        } else {
                                            format!("call_{name}_{tool_index}")
                                        }
                                    });
                                let call_id = match sig {
                                    Some(sig) => crate::protocol::gemini::encode_signature_in_call_id(&base_id, sig, &model_name),
                                    None => base_id,
                                };
                                let source_item_id = sig
                                    .filter(|s| !s.is_empty() && *s != crate::protocol::gemini::SKIP_THOUGHT_SIGNATURE_VALIDATOR)
                                    .map(|_| crate::protocol::call_ids::gemini_item_id(
                                        state.tool_names.item_id_prefix(&name), &call_id
                                    ));
                                let tool_call = json!({
                                    "index": tool_index,
                                    "id": call_id,
                                    "function": {
                                        "name": name,
                                        "arguments": args_str.clone(),
                                    }
                                });
                                match state.chat_tool_delta(&tool_call, image_routes.as_ref(), source_item_id) {
                                    Ok(events) => pending.extend(events),
                                    Err(err) => {
                                        if let Some(combined) = coalesce_events(&mut pending) { yield Ok(combined); }
                                        if let Some(failed) = state.emit_failed(err) {
                                            yield Ok(failed);
                                        }
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(metadata) = candidates.and_then(|c| c.first()).and_then(|candidate|
                    candidate.get("groundingMetadata").filter(|_| candidate.pointer("/content/parts").is_none()))
                    && let Err(error) = add_grounding(&mut state, &mut grounding, &mut pending, metadata)
                {
                    if let Some(combined) = coalesce_events(&mut pending) { yield Ok(combined); }
                    if let Some(failed) = state.emit_failed(error) {
                        yield Ok(failed);
                    }
                    return;
                }
                if let Some(combined) = coalesce_events(&mut pending) {
                    yield Ok(combined);
                }
            }
        }
        if !decoder.remaining().is_empty() || finish_reason.is_none() {
            if let Some(combined) = coalesce_events(&mut pending) {
                yield Ok(combined);
            }
            if let Some(failed) = state.emit_failed("Gemini stream ended unexpectedly") {
                yield Ok(failed);
            }
            return;
        }
        if let Err(err) = finish_stream(
            &mut state,
            &mut pending,
            image_routes.as_ref(),
            finish_reason.as_deref(),
            &grounding,
        ) {
            if let Some(combined) = coalesce_events(&mut pending) {
                yield Ok(combined);
            }
            if let Some(failed) = state.emit_failed(err) {
                yield Ok(failed);
            }
            return;
        }
        if let Some(combined) = coalesce_events(&mut pending) {
            yield Ok(combined);
        }
    }
}

fn add_grounding(
    state: &mut MapperState,
    grounding: &mut GroundingState,
    pending: &mut Vec<Bytes>,
    metadata: &Value,
) -> Result<(), String> {
    if let Some(queries) = metadata.get("webSearchQueries").and_then(Value::as_array) {
        for query in queries {
            let query = query
                .as_str()
                .filter(|text| !text.trim().is_empty())
                .ok_or("Gemini returned an invalid search query")?;
            if !grounding.queries.iter().any(|existing| existing == query) {
                if grounding.queries.len() >= 64 {
                    return Err("Gemini search query limit exceeded".to_owned());
                }
                grounding.queries.push(query.to_owned());
            }
        }
    }
    let chunks = metadata.get("groundingChunks").and_then(Value::as_array);
    for chunk in chunks.into_iter().flatten() {
        if let Some(web) = chunk.get("web") {
            let uri = web
                .get("uri")
                .and_then(Value::as_str)
                .ok_or("Gemini citation has no URL")?;
            let url = url::Url::parse(uri).map_err(|_| "Gemini citation URL is invalid")?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err("Gemini citation URL must use HTTP or HTTPS".to_owned());
            }
            let source = json!({"type":"url","url":uri});
            if !grounding.sources.contains(&source) {
                if grounding.sources.len() >= 256 {
                    return Err("Gemini citation limit exceeded".to_owned());
                }
                grounding.sources.push(source);
            }
        }
    }
    let Some(supports) = metadata.get("groundingSupports").and_then(Value::as_array) else {
        return Ok(());
    };
    let block = state
        .current_text
        .as_mut()
        .ok_or("Gemini citations have no text item")?;
    for support in supports {
        let start = support
            .pointer("/segment/startIndex")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let end = support
            .pointer("/segment/endIndex")
            .and_then(Value::as_u64)
            .ok_or("Gemini citation has no end offset")?;
        let start = usize::try_from(start).map_err(|_| "Gemini citation offset is too large")?;
        let end = usize::try_from(end).map_err(|_| "Gemini citation offset is too large")?;
        if start > end || block.text.get(start..end).is_none() {
            return Err("Gemini citation offsets are outside the text".to_owned());
        }
        let indices = support
            .get("groundingChunkIndices")
            .and_then(Value::as_array)
            .ok_or("Gemini citation has no source indices")?;
        for index in indices {
            let index = index
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .ok_or("Gemini citation has an invalid source index")?;
            let web = chunks
                .and_then(|chunks| chunks.get(index))
                .and_then(|chunk| chunk.get("web"))
                .ok_or("Gemini citation references an unknown web source")?;
            let uri = web["uri"].as_str().ok_or("Gemini citation has no URL")?;
            let annotation = json!({"type":"url_citation","url":uri,"title":web.get("title").and_then(Value::as_str).unwrap_or(uri),
                "start_index":block.text[..start].chars().count(), "end_index":block.text[..end].chars().count()});
            if block.annotations.contains(&annotation) {
                continue;
            }
            if block.annotations.len() >= 256 {
                return Err("Gemini annotation limit exceeded".to_owned());
            }
            pending.push(chat_event(
                "response.output_text.annotation.added",
                json!({"type":"response.output_text.annotation.added",
                "item_id":block.item_id,"output_index":block.output_index,"content_index":0,
                "annotation_index":block.annotations.len(),"annotation":annotation}),
            ));
            block.annotations.push(annotation);
        }
    }
    Ok(())
}

/// Turn a call to the stable loaded-tool dispatcher into the real client tool
/// call it names. Ordinary tool calls pass through.
fn dispatched_loaded_tool(
    tool_names: &ToolNameMap,
    name: &str,
    args: Value,
) -> Result<(String, Value), String> {
    if !tool_names.has_loaded_tool_dispatcher()
        || name != crate::protocol::gemini::LOADED_TOOL_DISPATCHER
    {
        return Ok((name.to_owned(), args));
    }
    let target = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|target| !target.is_empty())
        .ok_or_else(|| "loaded tool dispatcher call has no tool name".to_owned())?;
    let namespace = args
        .get("namespace")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|namespace| !namespace.is_empty());
    let arguments = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if !arguments.is_object() {
        return Err("loaded tool dispatcher arguments must be an object".to_owned());
    }
    if target == crate::protocol::gemini::LOADED_TOOL_DISPATCHER {
        return Err("loaded tool dispatcher cannot call itself".to_owned());
    }
    let upstream = tool_names
        .upstream_name_for_codex(namespace, target)
        .ok_or_else(|| format!("loaded tool dispatcher named an unknown tool: {target}"))?;
    Ok((upstream.to_owned(), arguments))
}
