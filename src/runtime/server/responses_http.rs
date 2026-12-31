use super::auth::check_gateway_auth;
use super::*;

pub(super) async fn responses(
    mut state: AppState,
    request: axum::extract::Request,
) -> Result<Response, GatewayError> {
    let (mut parts, body) = request.into_parts();
    let headers = &parts.headers;
    check_gateway_auth(&state, headers).await?;
    let mut body = super::request_body::parse_json(body).await?;
    let requested_model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("missing model".to_owned()))?
        .to_owned();
    super::remote::check_model(&state, headers, &requested_model)?;
    let continuation = match parts
        .extensions
        .remove::<Option<super::continuation::Anchor>>()
    {
        Some(Some(anchor)) => {
            let (turn, catalog) = anchor
                .prepare(
                    &mut body,
                    &requested_model,
                    crate::upstream::uses_responses_lite(headers),
                )
                .await?;
            state.bind_grant_catalog(catalog);
            Some(turn)
        }
        Some(None) if !body["previous_response_id"].is_null() => {
            return Err(GatewayError::BadRequest(
                "oversized continuation requires the full input".into(),
            ));
        }
        _ => None,
    };
    let route = state
        .gateway
        .resolve_responses_route(&requested_model, headers, &body)
        .await?;
    log_responses_route(&requested_model, &route);
    if crate::gateway::web_rounds::requested(&body) {
        return stream_system_web(&state, &parts, body, route, requested_model, continuation).await;
    }
    if super::compact::is_v2_compaction_request(&body) {
        let streaming = body["stream"] == true;
        let mut checkpoint = super::compact::context_checkpoint(
            &state,
            headers,
            crate::gateway::ContextBody::Consume(&mut body),
        )
        .await?;
        if checkpoint.is_none()
            && super::compact::prepare_v2_custom_compaction(&state, headers, &mut body, &route)
                .await?
        {
            checkpoint = Some(super::compact::local_compaction_response(
                &body,
                &requested_model,
            )?);
        }
        if let Some(response) = checkpoint {
            if let Some(turn) = continuation {
                turn.checkpoint(&response).await;
            }
            return super::compact::compaction_http_response(response, streaming);
        }
    }
    // Receipt-aware peers take the same accepted-attempt path for native
    // and custom models. Do not attach a second observer to the raw relay.
    let wants_receipt = headers.contains_key(super::remote::DEVICE_HEADER)
        && headers
            .get(crate::provider::remote::ROUTE_HEADER)
            .is_some_and(|v| v == "1");
    if continuation.is_none()
        && !wants_receipt
        && let Some((endpoint, upstream_model_id)) = route.native_responses()
        && !state.gateway.plan_required(&body, &route)
    {
        let (body, _) = crate::images::normalize_provider_images_blocking(body).await?;
        return forward_official_responses(&state, endpoint, upstream_model_id, headers, body)
            .await
            .inspect_err(|error| {
                crate::upstream::transport_log::log_provider_failure(
                    &endpoint.provider_id,
                    &requested_model,
                    upstream_model_id,
                    crate::provider::ProviderProtocol::OpenAiResponses,
                    error,
                );
            });
    }
    // Custom routes and response hooks consume a canonical stream internally.
    // Collect for JSON clients with the same total deadline as Chat/Messages.
    if (body["stream"] == false || body["stream"].is_null())
        && (route.native_responses().is_none()
            || state.gateway.plugins.has_gateway_hooks()
            || state.gateway.access.is_some()
            || continuation.is_some()
            || wants_receipt)
    {
        body["stream"] = Value::Bool(true);
        let state = state.with_downstream(ClientProtocol::Responses, false);
        let stream = stream_custom_responses(&state, headers, body, route).await?;
        let response = crate::gateway::collect_responses_json(stream).await?;
        if let Some(turn) = continuation {
            turn.record(&response).await;
        }
        return Ok(Json(response).into_response());
    }
    let stream = stream_custom_responses(&state, headers, body, route).await?;
    sse_response(match continuation {
        Some(turn) => turn.observe(stream),
        None => stream,
    })
}

async fn stream_system_web(
    state: &AppState,
    parts: &axum::http::request::Parts,
    mut body: Value,
    route: ResolvedModelRoute,
    model: String,
    continuation: Option<super::continuation::Turn>,
) -> Result<Response, GatewayError> {
    let tools = super::plugin_mcp::model_web_tools(state, parts).await?;
    let Ok(permit) = state.plugin_mcp_permits.clone().try_acquire_owned() else {
        return Ok(StatusCode::TOO_MANY_REQUESTS.into_response());
    };
    let streaming = body["stream"] == true;
    let state = state
        .clone()
        .with_downstream(ClientProtocol::Responses, streaming);
    body["stream"] = Value::Bool(true);
    let routing = crate::gateway::stable_session_routing(&parts.headers, &body)?;
    let plan = RequestPlan::from_route(route, body, routing, Some(model))?;
    let stream =
        crate::gateway::web_rounds::stream(&state.gateway, plan, &parts.headers, tools, permit)
            .await?;
    if streaming {
        return sse_response(match continuation {
            Some(turn) => turn.observe(stream),
            None => stream,
        });
    }
    let response = crate::gateway::collect_responses_json(stream).await?;
    if let Some(turn) = continuation {
        turn.record(&response).await;
    }
    Ok(Json(response).into_response())
}

fn log_responses_route(requested_model: &str, route: &ResolvedModelRoute) {
    match &route {
        ResolvedModelRoute::Fusion { profile_id } => {
            tracing::info!(
                catalog_slug = %requested_model,
                fusion_profile_id = %profile_id,
                route = "fusion",
                "routing responses request"
            );
        }
        ResolvedModelRoute::Provider {
            provider_id,
            upstream_model_id,
            ..
        } => {
            tracing::info!(
                catalog_slug = %requested_model,
                provider_id = %provider_id,
                upstream_model_id = %upstream_model_id,
                route = "provider",
                "routing responses request"
            );
        }
    }
}

pub(super) async fn stream_custom_responses(
    state: &AppState,
    headers: &HeaderMap,
    body: Value,
    route: ResolvedModelRoute,
) -> Result<ResponseStream, GatewayError> {
    let provider_routing = crate::gateway::stable_session_routing(headers, &body)?;
    let downstream_model = body.get("model").and_then(Value::as_str).map(str::to_owned);
    match route {
        provider_route @ ResolvedModelRoute::Provider { .. } => {
            let plan =
                RequestPlan::from_route(provider_route, body, provider_routing, downstream_model)?;
            let target = plan.target.clone();
            let stream = state.gateway.stream(plan, headers).await.inspect_err(|_| {
                state
                    .gateway
                    .plugins
                    .record_turn_error(&target.provider_id, &target.upstream_model_id)
            })?;
            Ok(state.gateway.plugins.observe_turn(
                stream,
                &target.provider_id,
                &target.upstream_model_id,
            ))
        }
        ResolvedModelRoute::Fusion { profile_id } => {
            let stream =
                stream_fusion_responses(state, headers, body, provider_routing, profile_id.clone())
                    .await
                    .inspect_err(|_| {
                        state
                            .gateway
                            .plugins
                            .record_turn_error("fusion", &profile_id)
                    })?;
            Ok(state
                .gateway
                .plugins
                .observe_turn(stream, "fusion", &profile_id))
        }
    }
}

async fn stream_fusion_responses(
    state: &AppState,
    headers: &HeaderMap,
    mut body: Value,
    provider_routing: Option<crate::gateway::UpstreamRouting>,
    profile_id: String,
) -> Result<ResponseStream, GatewayError> {
    let profile = state
        .config
        .fusion_profiles
        .iter()
        .find(|profile| profile.id == profile_id)
        .ok_or_else(|| GatewayError::BadRequest(format!("unknown fusion profile: {profile_id}")))?;
    let engine = FusionEngine::new(state.gateway.as_ref(), profile, body["model"].as_str())
        .with_headers(headers.clone())
        .with_runtime(std::sync::Arc::clone(&state.fusion));
    if should_fuse_turn(&body) {
        Ok(engine.stream_with_routing(body, provider_routing))
    } else {
        body["stream"] = Value::Bool(true);
        engine
            .stream_final_continuation(body, provider_routing.as_ref())
            .await
    }
}

fn sse_response(stream: ResponseStream) -> Result<Response, GatewayError> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .map_err(|err| GatewayError::Other(err.into()))
}

async fn forward_official_responses(
    state: &AppState,
    endpoint: &crate::upstream::BoundResponsesEndpoint,
    upstream_model_id: &str,
    headers: &HeaderMap,
    body: Value,
) -> Result<Response, GatewayError> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("official")
        .to_owned();
    let real_request = if body.get("stream").and_then(Value::as_bool) == Some(false) {
        None
    } else {
        state
            .gateway
            .warmup
            .note_official(&body, upstream_model_id, &model, headers)
    };
    let sent = state
        .gateway
        .send_official(endpoint, upstream_model_id, headers, body)
        .await?;
    let status = sent.response.status();
    let content_type = sent
        .response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("text/event-stream")
        .to_owned();
    if !status.is_success() {
        return Err(crate::upstream::body::response_error(
            sent.response,
            "official responses endpoint",
        )
        .await?);
    }
    let stream = crate::gateway::observe_upstream_cache_usage(
        sent.response.bytes_stream(),
        sent.observation,
    );
    let stream = state
        .gateway
        .warmup
        .track_real_stream(futures_util::StreamExt::boxed(stream), real_request);
    let body = if model != upstream_model_id && content_type.starts_with("application/json") {
        let mut response = super::request_body::parse_json(Body::from_stream(stream)).await?;
        if let Some(response_model) = response.get_mut("model") {
            *response_model = Value::String(model);
        }
        Body::from(response.to_string())
    } else if sent.plaintext_collaboration || model != upstream_model_id {
        Body::from_stream(crate::gateway::map_openai_responses_sse(
            stream,
            upstream_model_id.to_owned(),
            model,
            sent.plaintext_collaboration,
        ))
    } else {
        Body::from_stream(stream)
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .map_err(|err| GatewayError::Other(err.into()))
}
