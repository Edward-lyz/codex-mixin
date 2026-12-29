use super::auth::{check_gateway_auth, stable_session_routing};
use super::*;
use crate::anthropic::{ContentBlock, Message, MessageRequest};
use crate::provider::ProviderProtocol;
use async_stream::stream;
use serde::Deserialize;

pub(super) async fn messages(
    state: AppState,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let body = super::request_body::parse_json(body).await?;
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("missing model".to_owned()))?
        .to_owned();
    super::remote::check_model(&state, &headers, &model)?;
    let route = state.gateway.resolve_messages_route(&model).await?;
    messages_body(state, headers, body, &model, route).await
}

pub(super) async fn messages_body(
    state: AppState,
    headers: HeaderMap,
    body: Value,
    requested_model: &str,
    route: ResolvedModelRoute,
) -> Result<Response, GatewayError> {
    let (mut body, _) = crate::images::normalize_anthropic_images_blocking(
        body,
        crate::images::ImageCompressionProfile::Primary,
    )
    .await?;
    let stream_requested = body_stream_requested(&body);
    let state = state.with_downstream(ClientProtocol::Anthropic, stream_requested);
    if route.native_responses().is_some() {
        let request = normalize_message_request(&body, requested_model, false)?;
        let responses_body = crate::protocol::anthropic_compat::message_request_to_responses(
            &request,
            requested_model,
        )?;
        let plan = RequestPlan::from_route(
            route,
            responses_body,
            None,
            Some(requested_model.to_owned()),
        )?;
        return responses_compatible_message(
            &state,
            &headers,
            requested_model,
            stream_requested,
            plan,
        )
        .await;
    }
    let direct = match &route {
        ResolvedModelRoute::Provider {
            catalog_slug,
            failover_entry,
            ..
        } if state.gateway.access.is_none()
            && failover_entry
                .as_ref()
                .is_none_or(|entry| entry == catalog_slug)
            && !requested_model.starts_with(crate::config::FUSION_MODEL_PREFIX)
            && !requested_model.starts_with(crate::config::LEGACY_FUSION_MODEL_PREFIX) =>
        {
            Some(catalog_slug)
        }
        _ => None,
    };
    let Some(catalog_slug) = direct else {
        // Routes speak OpenAI Responses; translate Claude requests into them.
        let request = normalize_message_request(&body, requested_model, false)?;
        let responses_body = crate::protocol::anthropic_compat::message_request_to_responses(
            &request,
            requested_model,
        )?;
        let upstream =
            super::responses_http::stream_custom_responses(&state, &headers, responses_body, route)
                .await?;
        return anthropic_message_response(upstream, requested_model, stream_requested, false)
            .await;
    };
    // Use the selected route once. A second lookup by the client's spelling
    // could override an explicit review-model mapping.
    let resolved = state
        .gateway
        .selected_messages_model(requested_model, catalog_slug)?;
    let provider = resolved.provider;
    let upstream_model_id = resolved.upstream_model_id;
    state
        .gateway
        .require_managed_client(provider, &headers)
        .await?;
    let native_protocol = provider.endpoint_for_model(upstream_model_id).protocol
        == ProviderProtocol::AnthropicMessages;
    let native_passthrough = native_protocol && native_passthrough_body(&body);
    let mut request = normalize_message_request(&body, upstream_model_id, native_protocol)?;
    let routing = stable_session_routing(&headers, &body)?;
    let client_beta = client_anthropic_beta(&headers);
    if !native_protocol {
        let responses_body = crate::protocol::anthropic_compat::message_request_to_responses(
            &request,
            requested_model,
        )?;
        let plan = RequestPlan::provider(
            resolved.catalog_slug.to_owned(),
            provider.id().to_owned(),
            upstream_model_id.to_owned(),
            responses_body,
            routing,
            Some(requested_model.to_owned()),
        )?;
        return responses_compatible_message(
            &state,
            &headers,
            requested_model,
            stream_requested,
            plan,
        )
        .await;
    }
    let (required, observe) = state
        .gateway
        .plugins
        .native_policy(provider.id(), upstream_model_id);
    if required && native_passthrough {
        return Err(GatewayError::BadRequest(
            "native Messages payload cannot be represented with the active plugin policy".into(),
        ));
    }
    let contextual = routing.is_some()
        && state
            .gateway
            .context_engine()
            .is_some_and(|engine| engine.is_enabled());
    if !native_passthrough && (contextual || required || observe) {
        let responses_body =
            crate::protocol::anthropic_compat::native_message_request_to_responses(
                &request,
                &body,
                requested_model,
            )?;
        let mut plan = RequestPlan::provider(
            resolved.catalog_slug.to_owned(),
            provider.id().to_owned(),
            upstream_model_id.to_owned(),
            responses_body,
            routing,
            Some(requested_model.to_owned()),
        )?;
        request.messages.clear();
        request.system = None;
        let mut original_fields = body;
        if let Some(fields) = original_fields.as_object_mut() {
            fields.remove("messages");
        }
        plan.native_messages = Some((request, original_fields));
        return responses_compatible_message(
            &state,
            &headers,
            requested_model,
            stream_requested,
            plan,
        )
        .await;
    }
    let hash_key = routing.as_ref().map(|routing| routing.hash_key.clone());
    let client = crate::gateway::usage_client(&headers, &state.config.gateway_client_keys);
    let shape = crate::gateway::CacheShape::from_anthropic(&request);
    let mut passthrough_body = if native_passthrough {
        let mut raw = std::mem::take(&mut body);
        raw["model"] = json!(upstream_model_id);
        Some(raw)
    } else {
        cache_breakpoint_body(provider, upstream_model_id, &request)?
    };
    // One Messages operation session spans the initial send and its 413 image
    // fallback so an already-started 429 recovery budget is not reset by 413.
    let recovery_session = crate::upstream::new_anthropic_recovery_session();
    let first = recovery_session
        .scope(state.upstream.anthropic_stream_with_web_search_retry(
            provider,
            request,
            hash_key.as_deref(),
            client_beta.as_deref(),
            &mut passthrough_body,
        ))
        .await;
    let attempt = match first {
        Err(error @ GatewayError::UpstreamStatus { status, .. })
            if status == StatusCode::PAYLOAD_TOO_LARGE =>
        {
            if let Some(original) = passthrough_body.take() {
                body = original;
            }
            let send = NativeSend {
                state: &state,
                provider,
                upstream_model_id,
                native_protocol,
                native_passthrough,
                hash_key: hash_key.as_deref(),
                client_beta: client_beta.as_deref(),
            };
            recovery_session
                .scope(send.retry_with_compressed_images(body, error))
                .await?
        }
        other => other,
    };
    let upstream = attempt.inspect_err(|error| {
        record_native_failure(
            &state,
            provider.id(),
            resolved.catalog_slug,
            upstream_model_id,
            routing.as_ref(),
            &client,
            error,
        );
    })?;
    let observation = crate::gateway::record_provider_prefix(
        &state.cache_shapes,
        provider.id(),
        resolved.catalog_slug,
        upstream_model_id,
        routing.as_ref(),
        &client,
        shape,
    );
    let body = if stream_requested {
        Body::from_stream(relay_anthropic_stream(upstream, observation))
    } else {
        Body::from_stream(crate::gateway::observe_upstream_cache_usage(
            upstream,
            observation,
        ))
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            if stream_requested {
                "text/event-stream"
            } else {
                "application/json"
            },
        )
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .map_err(|err| GatewayError::Other(err.into()))
}

// Native server tools and opaque blocks cannot be represented in the shared
// Responses loop. Keep their original JSON for passthrough; placeholders only
// let the existing transport inspect routing and hosted-tool settings.
fn native_passthrough_body(body: &Value) -> bool {
    let mut passthrough = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools.iter().any(|tool| {
                tool.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| !matches!(kind, "custom" | "function"))
            })
        });
    if let Some(blocks) = body.get("system").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("text") {
                passthrough = true;
            }
        }
    }
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for message in messages {
            if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                for block in blocks {
                    if !matches!(
                        block.get("type").and_then(Value::as_str),
                        Some(
                            "text"
                                | "image"
                                | "thinking"
                                | "redacted_thinking"
                                | "tool_use"
                                | "tool_result"
                        )
                    ) {
                        passthrough = true;
                    }
                }
            }
        }
    }
    passthrough
}

async fn responses_compatible_message(
    state: &AppState,
    headers: &HeaderMap,
    requested_model: &str,
    stream_requested: bool,
    plan: RequestPlan,
) -> Result<Response, GatewayError> {
    let native = plan.native_messages.is_some();
    let target = plan.target.clone();
    let upstream = state.gateway.stream(plan, headers).await.inspect_err(|_| {
        state
            .gateway
            .plugins
            .record_turn_error(&target.provider_id, &target.upstream_model_id)
    })?;
    let upstream = state.gateway.plugins.observe_turn(
        upstream,
        &target.provider_id,
        &target.upstream_model_id,
    );
    anthropic_message_response(upstream, requested_model, stream_requested, native).await
}

async fn anthropic_message_response(
    upstream: crate::protocol::ResponseStream,
    requested_model: &str,
    stream_requested: bool,
    native: bool,
) -> Result<Response, GatewayError> {
    if stream_requested {
        let stream = crate::protocol::anthropic_compat::responses_to_anthropic_stream(
            upstream,
            requested_model.to_owned(),
            native,
        );
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(stream))
            .map_err(|err| GatewayError::Other(err.into()));
    }
    let collected = crate::gateway::collect_response_stream(upstream).await?;
    let message = crate::protocol::anthropic_compat::collected_to_anthropic_message(
        collected,
        requested_model,
    )?;
    Ok(Json(message).into_response())
}

fn body_stream_requested(body: &Value) -> bool {
    body.get("stream").and_then(Value::as_bool) == Some(true)
}

/// Betas an Anthropic-native client asked for, in header order.
///
/// Claude Code enables 1M context by sending `context-1m-2025-08-07` here, and
/// provider hosts gate some models on that header, so it must reach the
/// upstream instead of being dropped while the gateway rebuilds the request.
fn client_anthropic_beta(headers: &HeaderMap) -> Option<String> {
    let values = headers
        .get_all("anthropic-beta")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    (!values.is_empty()).then(|| values.join(","))
}

pub(super) fn normalize_message_request(
    body: &Value,
    upstream_model: &str,
    native: bool,
) -> Result<MessageRequest, GatewayError> {
    let max_tokens = body
        .get("max_tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| GatewayError::BadRequest("missing max_tokens".to_owned()))?;
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| GatewayError::BadRequest("missing messages".to_owned()))?;
    let messages = messages
        .iter()
        .map(|message| normalize_message(message, native))
        .collect::<Result<Vec<_>, GatewayError>>()?;
    let system = match body.get("system") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(vec![ContentBlock::Text { text: text.clone() }]),
        Some(Value::Array(blocks)) => Some(
            blocks
                .iter()
                .map(|block| {
                    if native && block.get("type").and_then(Value::as_str) != Some("text") {
                        Ok(ContentBlock::Text {
                            text: String::new(),
                        })
                    } else {
                        normalize_content_block(block, false)
                    }
                })
                .collect::<Result<Vec<_>, GatewayError>>()?,
        ),
        Some(_) => {
            return Err(GatewayError::BadRequest(
                "system must be a string or array".to_owned(),
            ));
        }
    };
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(MessageRequest {
        model: upstream_model.to_owned(),
        max_tokens,
        temperature: body.get("temperature").and_then(Value::as_f64),
        top_p: body.get("top_p").and_then(Value::as_f64),
        top_k: body.get("top_k").and_then(Value::as_u64),
        stream: body_stream_requested(body),
        speed: body.get("speed").and_then(Value::as_str).map(str::to_owned),
        messages,
        system,
        tools,
        tool_choice: body.get("tool_choice").cloned(),
        thinking: body.get("thinking").cloned(),
        output_config: body.get("output_config").cloned(),
        metadata: body.get("metadata").cloned(),
    })
}

fn normalize_message(message: &Value, native: bool) -> Result<Message, GatewayError> {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("message missing role".to_owned()))?
        .to_owned();
    let content = match message.get("content") {
        Some(Value::String(text)) => vec![ContentBlock::Text { text: text.clone() }],
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|block| normalize_content_block(block, native))
            .collect::<Result<Vec<_>, GatewayError>>()?,
        Some(_) => {
            return Err(GatewayError::BadRequest(
                "message content must be a string or array".to_owned(),
            ));
        }
        None => {
            return Err(GatewayError::BadRequest(
                "message missing content".to_owned(),
            ));
        }
    };
    Ok(Message { role, content })
}

fn normalize_content_block(block: &Value, native: bool) -> Result<ContentBlock, GatewayError> {
    if native
        && !matches!(
            block.get("type").and_then(Value::as_str),
            Some("text" | "image" | "thinking" | "redacted_thinking" | "tool_use" | "tool_result")
        )
    {
        return Ok(ContentBlock::Text {
            text: String::new(),
        });
    }
    ContentBlock::deserialize(block).map_err(|error| {
        GatewayError::BadRequest(format!("invalid Anthropic content block: {error}"))
    })
}

/// Serializes a non-passthrough Messages request with prompt-cache
/// breakpoints attached. Clients of the converted routes (Responses, Chat
/// Completions, Gemini) cannot express an Anthropic breakpoint, so the
/// outbound body carries one per cacheable region. An upstream that rejects a
/// pre-serialized body, or one that manages its own prompt cache, keeps the
/// typed request.
fn cache_breakpoint_body(
    provider: &crate::provider::ProviderRuntime,
    upstream_model_id: &str,
    request: &MessageRequest,
) -> Result<Option<Value>, GatewayError> {
    let policy = provider.endpoint_for_model(upstream_model_id).policy;
    if !policy.pre_serialized_body || policy.manages_prompt_cache {
        return Ok(None);
    }
    let mut outbound = serde_json::to_value(request)?;
    // Stricter Anthropic-compatible proxies only model text inside a tool
    // result, so media travels beside the block that produced it.
    crate::protocol::convert::hoist_tool_result_media(&mut outbound);
    crate::protocol::convert::add_anthropic_cache_breakpoints(&mut outbound);
    Ok(Some(outbound))
}

/// Inputs shared by the direct Messages send and its 413 retry.
struct NativeSend<'a> {
    state: &'a AppState,
    provider: &'a crate::provider::ProviderRuntime,
    upstream_model_id: &'a str,
    native_protocol: bool,
    native_passthrough: bool,
    hash_key: Option<&'a str>,
    client_beta: Option<&'a str>,
}

impl NativeSend<'_> {
    /// Resends a request the upstream rejected as too large with its images
    /// compressed; returns the original rejection when nothing shrank.
    async fn retry_with_compressed_images(
        &self,
        body: Value,
        rejected: GatewayError,
    ) -> Result<Result<AnthropicByteStream, GatewayError>, GatewayError> {
        let (fallback_body, stats) = crate::images::normalize_anthropic_images_blocking(
            body,
            crate::images::ImageCompressionProfile::PayloadFallback,
        )
        .await?;
        if stats.normalized_images == 0 || stats.saved_bytes == 0 {
            return Ok(Err(rejected));
        }
        tracing::warn!(
            provider_id = self.provider.id(),
            upstream_model_id = self.upstream_model_id,
            normalized_images = stats.normalized_images,
            saved_image_bytes = stats.saved_bytes,
            "retrying Anthropic Messages request after 413 with aggressively compressed images"
        );
        let fallback_request = normalize_message_request(
            &fallback_body,
            self.upstream_model_id,
            self.native_protocol,
        )?;
        let mut passthrough_body = if self.native_passthrough {
            let mut raw = fallback_body;
            raw["model"] = json!(self.upstream_model_id);
            Some(raw)
        } else {
            cache_breakpoint_body(self.provider, self.upstream_model_id, &fallback_request)?
        };
        Ok(self
            .state
            .upstream
            .anthropic_stream_with_web_search_retry(
                self.provider,
                fallback_request,
                self.hash_key,
                self.client_beta,
                &mut passthrough_body,
            )
            .await)
    }
}

/// Direct Messages requests skip the shared provider path, so their upstream
/// failures are counted here.
fn record_native_failure(
    state: &AppState,
    provider_id: &str,
    catalog_slug: &str,
    upstream_model_id: &str,
    routing: Option<&crate::gateway::UpstreamRouting>,
    client: &str,
    error: &GatewayError,
) {
    if let Some(reason) = crate::gateway::upstream_failure_reason(error) {
        crate::upstream::transport_log::log_provider_failure(
            provider_id,
            catalog_slug,
            upstream_model_id,
            ProviderProtocol::AnthropicMessages,
            error,
        );
        state
            .cache_shapes
            .record_failed_turn(crate::gateway::FailedTurn {
                provider_id,
                catalog_slug,
                upstream_model_id,
                routing,
                client,
                protocol: ProviderProtocol::AnthropicMessages,
                error: reason,
            });
    }
}

fn observe_native_event(
    event: crate::protocol::sse::SseEvent,
    observer: &mut Option<crate::gateway::UpstreamCacheObserver>,
) -> Result<bool, &'static str> {
    let mut payload: Value =
        serde_json::from_str(&event.data).map_err(|_| "invalid upstream Messages event")?;
    if !payload.is_object() {
        return Err("invalid upstream Messages event");
    }
    // Some native streams carry the kind in the SSE field alone. Normalize
    // the observation only; forward the provider's original frame verbatim.
    if let Some(kind) = event.event.as_deref()
        && (kind == "error" || payload["type"].is_null())
    {
        payload["type"] = json!(kind);
    }
    if let Some(observer) = observer {
        observer.observe_value(&payload);
    }
    Ok(matches!(
        payload["type"].as_str(),
        Some("message_stop" | "error")
    ))
}

fn relay_anthropic_stream(
    upstream: AnthropicByteStream,
    observation: Option<crate::gateway::PrefixObservation>,
) -> BoxStream<'static, Result<Bytes, Infallible>> {
    stream! {
        // Bound the unfinished frame, not the length of a streamed reply.
        const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
        let mut upstream = upstream;
        let mut decoder = crate::protocol::sse::SseDecoder::default();
        let mut observer = observation.map(crate::gateway::UpstreamCacheObserver::new);
        let message = loop {
            // Either end of transport resolves a pending standalone CR.
            // Accept a complete terminal frame before reporting a reset.
            let (bytes, ended) = match upstream.next().await {
                Some(Ok(bytes)) if bytes.is_empty() => continue,
                Some(Ok(bytes)) => (bytes, None),
                Some(Err(error)) if error.is_timeout() => (Bytes::new(), Some("upstream Messages stream timed out")),
                Some(Err(_)) => (Bytes::new(), Some("upstream Messages stream interrupted")),
                None => (Bytes::new(), Some("upstream Messages stream ended before message_stop")),
            };
            let mut accepted = Vec::new();
            let mut terminal = false;
            let mut failure = None;
            decoder.push_framed(&bytes, |raw, event| {
                if terminal || failure.is_some() {
                    return;
                }
                if raw.len() > MAX_FRAME_BYTES {
                    failure = Some("upstream Messages event is too large");
                    return;
                }
                // The general SSE decoder tolerates non-UTF-8 fields. A
                // native relay writes the original bytes, so validate them
                // before either observing the event or accepting the frame.
                if std::str::from_utf8(raw).is_err() {
                    failure = Some("invalid upstream Messages event");
                    return;
                }
                if let Some(event) = event {
                    match observe_native_event(event, &mut observer) {
                        Ok(done) => terminal = done,
                        Err(message) => {
                            failure = Some(message);
                            return;
                        }
                    }
                }
                accepted.extend_from_slice(raw);
            });
            if !accepted.is_empty() {
                yield Ok(Bytes::from(accepted));
            }
            if terminal {
                return;
            }
            if let Some(message) = failure.or(ended) {
                break message;
            }
            if decoder.remaining().len() > MAX_FRAME_BYTES {
                break "upstream Messages event is too large";
            }
        };
        if let Some(observer) = observer.as_mut() {
            observer.record_stream_failure(message);
        }
        let error = json!({"type":"error","error":{"type":"api_error","message":message}});
        if let Ok(event) = encode_event("error", &error) {
            yield Ok(event);
        }
    }
    .boxed()
}
