use super::auth::{check_gateway_auth, stable_session_routing};
use super::*;
use crate::anthropic::{ContentBlock, Message, MessageRequest};
use crate::provider::ProviderProtocol;
use async_stream::stream;
use serde::Deserialize;

pub(super) async fn messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, GatewayError> {
    check_gateway_auth(&state, &headers).await?;
    let body = super::request_body::parse_json(body).await?;
    messages_body(state, headers, body).await
}

pub(super) async fn messages_body(
    state: AppState,
    headers: HeaderMap,
    body: Value,
) -> Result<Response, GatewayError> {
    let (mut body, _) = crate::images::normalize_anthropic_images_blocking(
        body,
        crate::images::ImageCompressionProfile::Primary,
    )
    .await?;
    let requested_model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("missing model".to_owned()))?
        .to_owned();
    let requested_model = requested_model.as_str();
    let route = state.gateway.resolve_model_route(requested_model).await?;
    // Inspect the original Messages envelope before compatibility conversion. A signed
    // thinking block or a native tool result cannot be reconstructed from Responses.
    let direct_executor = state
        .coordinator_profile(&route)
        .filter(|_| !super::request_body::plain_coordinator_messages(&body, false))
        .map(|profile| profile.final_model.as_str());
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
            body_stream_requested(&body),
            plan,
        )
        .await;
    }
    if direct_executor.is_none()
        && (matches!(route, ResolvedModelRoute::Fusion { .. })
            || requested_model.starts_with(crate::config::FUSION_MODEL_PREFIX))
    {
        // Routes speak OpenAI Responses; translate Claude requests into them.
        let request = normalize_message_request(&body, requested_model, false)?;
        let responses_body = crate::protocol::anthropic_compat::message_request_to_responses(
            &request,
            requested_model,
        )?;
        let upstream =
            super::responses_http::stream_custom_responses(&state, &headers, responses_body, route)
                .await?;
        return anthropic_message_response(
            upstream,
            requested_model,
            body_stream_requested(&body),
            false,
        )
        .await;
    }
    let resolved = if let Some(model) = direct_executor {
        state.gateway.resolved_provider_model(model).ok().filter(|r|
            r.provider.endpoint_for_model(r.upstream_model_id).protocol == ProviderProtocol::AnthropicMessages)
            .ok_or_else(|| GatewayError::BadRequest("This Messages request requires a native Anthropic executor; its state cannot be converted safely.".into()))?
    } else {
        state
            .gateway
            .resolve_native_provider_model(requested_model)?
    };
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
    let stream_requested = body_stream_requested(&body);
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
    let client = state.gateway.client_identity(&headers);
    let shape = crate::gateway::CacheShape::from_anthropic(&request);
    // After native plugin/context handling, relay the coordinator's executor payload
    // from the original JSON. Re-serializing the typed view loses tool_result.is_error,
    // stop_sequences, and future native-only fields.
    let relay_native_json = native_passthrough || direct_executor.is_some();
    let mut passthrough_body = if relay_native_json {
        let mut raw = std::mem::take(&mut body);
        raw["model"] = json!(upstream_model_id);
        Some(raw)
    } else {
        cache_breakpoint_body(provider, upstream_model_id, &request)?
    };
    let first = state
        .upstream
        .anthropic_stream_with_web_search_retry(
            provider,
            request,
            hash_key.as_deref(),
            client_beta.as_deref(),
            &mut passthrough_body,
        )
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
                native_passthrough: relay_native_json,
                hash_key: hash_key.as_deref(),
                client_beta: client_beta.as_deref(),
            };
            send.retry_with_compressed_images(body, error).await?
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
    let upstream = crate::gateway::observe_upstream_cache_usage(upstream, observation).boxed();
    let stream = relay_anthropic_stream(upstream);
    let body = Body::from_stream(stream);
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
    let upstream = state.gateway.stream(plan, headers).await?;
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

fn relay_anthropic_stream(
    upstream: AnthropicByteStream,
) -> BoxStream<'static, Result<Bytes, Infallible>> {
    stream! {
        let mut upstream = upstream;
        while let Some(chunk) = upstream.next().await {
            match chunk {
                Ok(bytes) => yield Ok(bytes),
                Err(error) => {
                    let error = json!({
                        "type": "error",
                        "error": {
                            "type": "api_error",
                            "message": error.to_string()
                        }
                    });
                    if let Ok(event) = encode_event("error", &error) {
                        yield Ok(event);
                    }
                    return;
                }
            }
        }
    }
    .boxed()
}
