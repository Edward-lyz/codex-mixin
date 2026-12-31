use std::borrow::Cow;
use std::time::Instant;

use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::config::ensure_compaction_secret;
use crate::error::GatewayError;
use crate::gateway::{
    CacheShape, GatewayExecutor, observe_upstream_cache_usage, record_provider_prefix,
};
use crate::protocol::convert::{WebSearchTool, gateway_thinking_text, responses_to_anthropic};
use crate::protocol::gemini::convert_to_gemini;
use crate::protocol::model_reasoning::anthropic_thinking_kind_with_advertised;
use crate::protocol::openai_chat::responses_to_openai_chat;
use crate::protocol::openai_events::{
    UpstreamAttemptMetadata, browser_completion_convention, map_anthropic_sse_with_image_routes,
    map_gemini_sse_with_image_routes, map_openai_chat_sse, map_openai_chat_sse_with_usage,
};
use crate::provider::{ProviderProtocol, ProviderRuntime, WirePolicy};
use crate::upstream::transport_log::{is_local_limit, log_provider_failure, safe_error_kind};

use super::responses::map_responses_with_timeout;
use super::{ResponseStream, UpstreamRouting};

// Read lazily: only requests replaying a compaction item need the secret.
fn compaction_secret() -> Result<String, GatewayError> {
    ensure_compaction_secret().map_err(GatewayError::Other)
}

pub(crate) struct ProviderResponseRequest<'a> {
    pub(crate) body: &'a mut Value,
    pub(crate) catalog_slug: &'a str,
    pub(crate) provider_id: &'a str,
    pub(crate) upstream_model_id: &'a str,
    pub(crate) routing: Option<&'a UpstreamRouting>,
    pub(crate) downstream_model: Option<&'a str>,
    pub(crate) headers: &'a axum::http::HeaderMap,
    pub(crate) native_messages: Option<&'a (crate::anthropic::MessageRequest, Value)>,
    // Only internal control-plane callers may set this.
    pub(crate) authorized_control_plane: bool,
}

struct ProviderRequestContext<'a> {
    executor: &'a GatewayExecutor,
    provider: &'a ProviderRuntime,
    upstream_model_id: &'a str,
    catalog_slug: &'a str,
    downstream_model: &'a str,
    routing: Option<&'a UpstreamRouting>,
    body: &'a mut Value,
    advertised_thinking: Option<bool>,
    web_search_enabled: bool,
    native_messages: Option<&'a (crate::anthropic::MessageRequest, Value)>,
    headers: &'a axum::http::HeaderMap,
    wire_policy: WirePolicy,
    track_warmup: bool,
    attempt_metadata: Option<UpstreamAttemptMetadata>,
}

#[allow(clippy::too_many_arguments)]
fn record_provider_stream_failure(
    executor: &GatewayExecutor,
    provider: &ProviderRuntime,
    catalog_slug: &str,
    upstream_model_id: &str,
    routing: Option<&UpstreamRouting>,
    headers: &axum::http::HeaderMap,
    protocol: ProviderProtocol,
    error: &GatewayError,
) {
    let reason = upstream_failure_reason(error);
    let http_status = match error {
        GatewayError::UpstreamStatus { status, .. } if !is_local_limit(error) => {
            Some(status.as_u16())
        }
        _ => None,
    };
    executor.plugins.record_request_failure(
        provider.id(),
        catalog_slug,
        upstream_model_id,
        http_status,
        reason
            .clone()
            .unwrap_or_else(|| safe_error_kind(error).to_owned()),
    );
    if let Some(reason) = reason {
        log_provider_failure(
            provider.id(),
            catalog_slug,
            upstream_model_id,
            protocol,
            error,
        );
        executor.cache_shapes.record_failed_turn(super::FailedTurn {
            provider_id: provider.id(),
            catalog_slug,
            upstream_model_id,
            routing,
            client: &executor.usage_agent(headers),
            protocol,
            error: reason,
        });
    }
}

async fn authorize_provider_request(
    executor: &GatewayExecutor,
    provider: &ProviderRuntime,
    headers: &axum::http::HeaderMap,
    authorized_control_plane: bool,
) -> Result<(), GatewayError> {
    if authorized_control_plane {
        return Ok(());
    }
    executor.require_managed_client(provider, headers).await
}

pub(crate) async fn stream_provider_response(
    executor: &GatewayExecutor,
    request: ProviderResponseRequest<'_>,
) -> Result<ResponseStream, GatewayError> {
    stream_provider_attempt(executor, request, None).await
}

pub(super) async fn stream_provider_attempt(
    executor: &GatewayExecutor,
    request: ProviderResponseRequest<'_>,
    guard_metadata: Option<UpstreamAttemptMetadata>,
) -> Result<ResponseStream, GatewayError> {
    let negotiated = crate::upstream::uses_responses_lite(request.headers);
    if negotiated
        && request.native_messages.is_none()
        && executor
            .providers
            .provider(request.provider_id)
            .is_some_and(|p| p.translates_client_tools(request.upstream_model_id))
        && let Some(tools) = crate::protocol::convert::lite_window::for_request(request.body, true)
    {
        request.body["tools"] = Value::Array(tools.into_owned());
        // Project only this concrete local attempt. Returned bodies are also
        // used for fallback and socket history; retain their original shape.
        let result = stream_provider_projected(
            executor,
            ProviderResponseRequest {
                body: &mut *request.body,
                ..request
            },
            guard_metadata,
        )
        .await;
        if let Some(fields) = request.body.as_object_mut() {
            fields.remove("tools");
        }
        return result;
    }
    stream_provider_projected(executor, request, guard_metadata).await
}

async fn stream_provider_projected(
    executor: &GatewayExecutor,
    request: ProviderResponseRequest<'_>,
    guard_metadata: Option<UpstreamAttemptMetadata>,
) -> Result<ResponseStream, GatewayError> {
    let ProviderResponseRequest {
        body,
        catalog_slug,
        provider_id,
        upstream_model_id,
        routing,
        downstream_model,
        headers,
        native_messages,
        authorized_control_plane,
    } = request;
    let provider = executor.providers.provider(provider_id).ok_or_else(|| {
        GatewayError::Other(
            crate::error::ModelUnavailable(format!("unknown provider: {provider_id}")).into(),
        )
    })?;
    let is_thread_title = native_messages.is_none()
        && provider.definition().codex_thread_title_model.as_deref() == Some(upstream_model_id)
        && super::router::is_codex_thread_title(headers, body)?;
    // Title requests can inherit an agent's tools and conflicting instructions.
    // Normalize only the outbound view; context replay must retain the input.
    let mut title_body = is_thread_title.then(|| body.clone());
    let body = title_body.as_mut().unwrap_or(body);
    apply_sampling_policy(provider, upstream_model_id, body);
    let downstream_model = downstream_model.unwrap_or(catalog_slug);
    let endpoint = provider.endpoint_for_model(upstream_model_id);
    let protocol = endpoint.protocol;
    let web_search_enabled = !is_thread_title
        && protocol == ProviderProtocol::AnthropicMessages
        && executor.web_search_enabled_for_target(provider_id, upstream_model_id);
    let wire_policy = endpoint.policy;
    let advertised_thinking = provider.model_supports_thinking(upstream_model_id);
    let track_warmup = !authorized_control_plane
        && !is_thread_title
        && provider
            .definition()
            .cache_warmup_policy()
            .is_some_and(|policy| policy.enabled);
    let native_warmup = protocol == ProviderProtocol::GoogleGemini
        || provider.definition().preset_id.as_deref()
            == Some(crate::provider::CLAUDE_CODE_PRESET_ID);
    let real_request = (track_warmup && !native_warmup)
        .then(|| {
            executor.warmup.note_responses(&ProviderResponseRequest {
                body,
                catalog_slug,
                provider_id,
                upstream_model_id,
                routing,
                downstream_model: None,
                headers,
                native_messages,
                authorized_control_plane,
            })
        })
        .flatten();
    let mut updates = Vec::new();
    if (protocol != ProviderProtocol::OpenAiResponses || is_thread_title)
        && let Some(input) = body.get("input").and_then(Value::as_array)
    {
        for item in input
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("configuration_update"))
        {
            let mut applied = false;
            for (field, setting) in [("reasoning", "effort"), ("text", "format")] {
                let Some(update) = item.get(field) else {
                    continue;
                };
                if field == "reasoning" && update.is_object() && update.get(setting).is_none() {
                    applied = true;
                    continue;
                }
                let value = update.get(setting).ok_or_else(|| {
                    GatewayError::BadRequest(format!(
                        "configuration_update requires {field}.{setting}"
                    ))
                })?;
                let valid = match field {
                    "reasoning" => {
                        value.is_null()
                            || matches!(
                                value.as_str(),
                                Some(
                                    "none"
                                        | "minimal"
                                        | "low"
                                        | "medium"
                                        | "high"
                                        | "xhigh"
                                        | "max"
                                        | "ultra"
                                )
                            )
                    }
                    _ => match value.get("type").and_then(Value::as_str) {
                        Some("text") => true,
                        Some("json_schema") => value.get("schema").is_some_and(Value::is_object),
                        _ => false,
                    },
                };
                if !valid {
                    return Err(GatewayError::BadRequest(format!(
                        "invalid configuration_update {field}.{setting}"
                    )));
                }
                // Preserve sibling fields such as summary/verbosity. Each setting
                // changes independently and the last update in input wins.
                if body
                    .get(field)
                    .is_some_and(|target| !target.is_null() && !target.is_object())
                {
                    return Err(GatewayError::BadRequest(format!(
                        "{field} must be an object"
                    )));
                }
                updates.push((field, setting, value.clone()));
                applied = true;
            }
            if !applied {
                return Err(GatewayError::BadRequest(
                    "configuration_update requires reasoning or text".to_owned(),
                ));
            }
        }
    }
    authorize_provider_request(executor, provider, headers, authorized_control_plane).await?;
    let mut restored = Vec::new();
    for (field, setting, value) in updates {
        let parent = if body.get(field).is_some_and(Value::is_object) {
            None
        } else {
            let parent = body.as_object_mut().and_then(|fields| fields.remove(field));
            body[field] = json!({});
            Some(parent)
        };
        let target = body
            .get_mut(field)
            .and_then(Value::as_object_mut)
            .ok_or_else(|| GatewayError::BadRequest(format!("{field} must be an object")))?;
        let previous = target.insert(setting.to_owned(), value);
        restored.push((field, setting, previous, parent));
    }
    if is_thread_title {
        prepare_title_body(body)?;
    }
    // Fold Mixin's own instructions in after every internal instruction above
    // has been marked, and before the protocol conversion.
    super::system_prompt::apply(body);
    let session_id = routing
        .map(|routing| routing.session_id.as_str())
        .unwrap_or("default");
    // Native replay uses more than canonical input (system, tools and additional wire
    // fields). Both views must be redacted under ONE session before conversion restores them.
    let (redaction, replay) = protect_native_replay(
        executor,
        provider.id(),
        upstream_model_id,
        session_id,
        body,
        native_messages,
    )
    .await?;
    let native_messages = replay.as_ref().or(native_messages);
    let attempt_metadata = guard_metadata.or_else(|| executor.plugins.upstream_attempt_metadata());
    let ctx = ProviderRequestContext {
        executor,
        provider,
        upstream_model_id,
        catalog_slug,
        downstream_model,
        routing,
        body: &mut *body,
        advertised_thinking,
        web_search_enabled,
        native_messages,
        headers,
        wire_policy,
        track_warmup,
        attempt_metadata: attempt_metadata.clone(),
    };
    let result = match protocol {
        ProviderProtocol::AnthropicMessages => stream_anthropic_messages(ctx).await,
        ProviderProtocol::OpenAiChat => stream_openai_chat(ctx).await,
        ProviderProtocol::OpenAiResponses => stream_openai_responses(ctx).await,
        ProviderProtocol::GoogleGemini => stream_gemini(ctx).await,
    };
    if let Err(error) = &result {
        record_provider_stream_failure(
            executor,
            provider,
            catalog_slug,
            upstream_model_id,
            routing,
            headers,
            protocol,
            error,
        );
    }
    for (field, setting, previous, parent) in restored.into_iter().rev() {
        if let Some(parent) = parent {
            restore_optional_field(body, field, parent);
        } else if let Some(target) = body.get_mut(field).and_then(Value::as_object_mut) {
            restore_optional_field_in_map(target, setting, previous);
        }
    }
    result.map(|stream| {
        let stream = executor.warmup.track_real_stream(stream, real_request);
        executor.plugins.wrap_response_stream_with_metadata(
            stream,
            provider.id(),
            catalog_slug,
            upstream_model_id,
            redaction,
            attempt_metadata,
        )
    })
}

fn prepare_title_body(body: &mut Value) -> Result<(), GatewayError> {
    let format = body
        .pointer("/text/format")
        .filter(|format| format.get("type").and_then(Value::as_str) == Some("json_schema"))
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "type":"json_schema", "name":"thread_title", "strict":true,
                "schema":{
                    "type":"object",
                    "properties":{
                        "title":{"type":"string","minLength":1,"maxLength":60},
                        "description":{"type":"string","minLength":1}
                    },
                    "required":["title","description"],
                    "additionalProperties":false
                }
            })
        });
    if body.get("text").is_none_or(Value::is_null) {
        body["text"] = json!({});
    }
    body.get_mut("text")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| GatewayError::BadRequest("text must be an object".to_owned()))?
        .insert("format".to_owned(), format.clone());
    if let Some(Value::String(text)) = body.get("input") {
        body["input"] = json!([{"type":"message","role":"user","content":text}]);
    }
    let input = body
        .get_mut("input")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| GatewayError::BadRequest("input must be a string or array".to_owned()))?;
    for item in input.iter_mut() {
        match item.get("type").and_then(Value::as_str) {
            Some("additional_tools" | "tool_search_output") => item["tools"] = json!([]),
            Some("configuration_update") => {
                item["text"]["format"] = format.clone();
            }
            _ => {}
        }
    }
    // Keep this in the initial developer block: Anthropic conversion maps
    // later developer messages to user content to preserve prefix caching.
    let instruction_index = input
        .iter()
        .position(|item| {
            matches!(
                item.get("role").and_then(Value::as_str),
                Some("user" | "assistant")
            )
        })
        .unwrap_or(input.len());
    input.insert(instruction_index, super::system_prompt::internal_message("developer", format!("For this metadata task, return ONLY a valid JSON object with exactly two string fields: title and description. Do not use Markdown, labels, or code fences. Do not call any tools. The request to write plain text applies to the field values, not the response format. Keep the title concise and comfortably within the schema's maxLength. Follow this JSON schema: {}", format["schema"])));
    body["tools"] = json!([]);
    body["tool_choice"] = json!("none");
    body["parallel_tool_calls"] = json!(false);
    Ok(())
}

fn apply_sampling_policy(provider: &ProviderRuntime, model: &str, body: &mut Value) {
    if provider
        .definition()
        .request_policy
        .plugin_no_sampling
        .contains(model)
        && let Some(request) = body.as_object_mut()
    {
        request.remove("temperature");
        request.remove("top_p");
    }
}

type NativeReplay = (crate::anthropic::MessageRequest, Value);
type ProtectedReplay = (
    Option<std::sync::Arc<crate::plugin::RedactionSession>>,
    Option<NativeReplay>,
);
async fn protect_native_replay(
    executor: &GatewayExecutor,
    provider: &str,
    model: &str,
    session: &str,
    body: &mut Value,
    native_messages: Option<&NativeReplay>,
) -> Result<ProtectedReplay, GatewayError> {
    let mut replay = None;
    let redaction = if let Some((native, original)) = native_messages
        && executor.plugins.redacts(provider)
    {
        let mut typed = serde_json::to_value(native)?;
        let mut original = original.clone();
        let session = executor
            .plugins
            .before_request_with_replay(
                provider,
                model,
                session,
                body,
                &mut [&mut typed, &mut original],
            )
            .await?;
        replay = Some((serde_json::from_value(typed)?, original));
        session
    } else {
        executor
            .plugins
            .before_request(provider, model, session, body)
            .await?
    };
    Ok((redaction, replay))
}

async fn stream_anthropic_messages(
    ctx: ProviderRequestContext<'_>,
) -> Result<ResponseStream, GatewayError> {
    let ProviderRequestContext {
        executor,
        provider,
        upstream_model_id,
        catalog_slug,
        downstream_model,
        routing,
        body,
        advertised_thinking,
        web_search_enabled,
        native_messages,
        headers,
        wire_policy,
        track_warmup,
        attempt_metadata,
    } = ctx;
    let body: &Value = body;
    let mut downstream_body = response_metadata_request(body, downstream_model);
    if native_messages.is_some() {
        downstream_body["__mixin_native_messages"] = Value::Bool(true);
    }
    let auto_thinking_kind =
        anthropic_thinking_kind_with_advertised(upstream_model_id, advertised_thinking);
    let reasoning = upstream_reasoning(body, advertised_thinking);
    let convert = |default_max_tokens| {
        let mut converted = responses_to_anthropic(
            body,
            Some(upstream_model_id),
            reasoning.as_deref(),
            if native_messages.is_some() {
                crate::config::ThinkingMode::Off
            } else {
                executor.config.thinking_mode
            },
            default_max_tokens,
            web_search_enabled.then_some(WebSearchTool {
                tool_type: &executor.config.web_search_tool_type,
                max_uses: executor.config.web_search_max_uses,
            }),
            wire_policy.mcp_bridge_names,
            wire_policy.unsigned_thinking_replay,
            auto_thinking_kind,
            &compaction_secret,
        )?;
        if let Some((native, _)) = native_messages {
            converted.request.thinking = native.thinking.clone();
            converted.request.output_config = native.output_config.clone();
            converted.request.speed = native.speed.clone();
            converted.request.metadata = native.metadata.clone();
            converted.request.tool_choice = native.tool_choice.clone();
            let mut tools = native.tools.clone();
            tools.retain(|tool| {
                !tool
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(crate::context::types::is_context_tool)
            });
            tools.extend(converted.request.tools);
            converted.request.tools = tools;
        }
        Ok::<_, GatewayError>(converted)
    };
    let send = |converted: crate::protocol::convert::ConvertedRequest| async move {
        let started_at = Instant::now();
        let shape = CacheShape::from_anthropic(&converted.request);
        let mut native_body = match native_messages {
            Some((_, original)) => Some(crate::protocol::convert::native_messages_body(
                body,
                &converted.request,
                original,
                wire_policy.unsigned_thinking_replay,
                &compaction_secret,
            )?),
            None => None,
        };
        // Responses, Chat Completions and Gemini clients cannot express an
        // Anthropic cache breakpoint, so the converted body gets one per
        // cacheable region. A native Messages body already carries the
        // client's own breakpoints and the helper leaves those untouched.
        // Kiro rejects a pre-serialized body and the Claude Code CLI manages
        // its own prompt cache.
        if wire_policy.pre_serialized_body && !wire_policy.manages_prompt_cache {
            let mut outbound = match native_body.take() {
                Some(body) => body,
                None => serde_json::to_value(&converted.request)?,
            };
            // Stricter Anthropic-compatible proxies only model text inside a
            // tool result, so media travels beside the block that produced it.
            crate::protocol::convert::hoist_tool_result_media(&mut outbound);
            crate::protocol::convert::add_anthropic_cache_breakpoints(&mut outbound);
            native_body = Some(outbound);
        }
        if provider.definition().preset_id.as_deref()
            == Some(crate::provider::CLAUDE_CODE_PRESET_ID)
        {
            // One CLI process per client thread; the affinity hash may be
            // shared by a forked subagent and would mix their processes.
            let real_request = if track_warmup {
                executor.warmup.note_claude(
                    provider.id(),
                    routing.map(|routing| routing.session_id.as_str()),
                    &converted.request,
                    started_at,
                )
            } else {
                None
            };
            let upstream = executor
                .upstream
                .send_claude_code(
                    provider,
                    &converted.request,
                    routing.map(|routing| routing.session_id.as_str()),
                )
                .await?;
            return Ok::<_, GatewayError>((upstream, shape, converted.tool_names, real_request));
        }
        let upstream = executor
            .upstream
            .anthropic_stream_with_web_search_retry(
                provider,
                converted.request,
                routing.map(|routing| routing.hash_key.as_str()),
                native_messages
                    .and_then(|_| {
                        let values = headers
                            .get_all("anthropic-beta")
                            .iter()
                            .filter_map(|v| v.to_str().ok())
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .collect::<Vec<_>>();
                        (!values.is_empty()).then(|| values.join(","))
                    })
                    .as_deref(),
                &mut native_body,
            )
            .await?;
        Ok::<_, GatewayError>((upstream, shape, converted.tool_names, None))
    };
    let declared_max_tokens = provider
        .model_max_output_tokens(upstream_model_id)
        .unwrap_or(executor.config.default_max_tokens);
    let default_max_tokens =
        executor
            .output_limits
            .default_for(provider.id(), upstream_model_id, declared_max_tokens);
    let converted = convert(default_max_tokens)?;
    let requested = converted.request.max_tokens;
    let defaulted = converted.max_tokens_defaulted;
    let (upstream, shape, tool_names, real_request) = match send(converted).await {
        Err(GatewayError::UpstreamStatus {
            status,
            body: error_body,
            content_type,
            context,
        }) if defaulted && status.is_client_error() => {
            if let Some(limit) =
                super::output_limit::output_limit_from_error(&error_body, requested)
            {
                tracing::warn!(
                    provider_id = provider.id(),
                    upstream_model_id = %upstream_model_id,
                    requested,
                    limit,
                    "provider rejected the default output budget; retrying with its limit"
                );
                let sent = send(convert(limit)?).await?;
                executor
                    .output_limits
                    .record(provider.id(), upstream_model_id, limit);
                sent
            } else {
                return Err(GatewayError::UpstreamStatus {
                    status,
                    body: error_body,
                    content_type,
                    context,
                });
            }
        }
        result => result?,
    };
    let observation = record_provider_prefix(
        &executor.cache_shapes,
        provider.id(),
        catalog_slug,
        upstream_model_id,
        routing,
        &executor.usage_agent(headers),
        shape,
    );
    let upstream = super::cache_shape::observe_provider_stream(
        upstream,
        observation,
        native_messages.is_none(),
    );
    let browser_completion = browser_completion_convention(body, &tool_names);
    let response = map_anthropic_sse_with_image_routes(
        upstream,
        downstream_body,
        tool_names,
        executor.custom_image_routes(provider),
        wire_policy.unsigned_thinking_replay,
        attempt_metadata,
        browser_completion,
    )
    .boxed();
    Ok(executor.warmup.track_real_stream(response, real_request))
}

async fn stream_openai_chat(
    ctx: ProviderRequestContext<'_>,
) -> Result<ResponseStream, GatewayError> {
    let ProviderRequestContext {
        executor,
        provider,
        upstream_model_id,
        catalog_slug,
        downstream_model,
        routing,
        body,
        advertised_thinking,
        headers,
        attempt_metadata,
        ..
    } = ctx;
    let managed_native = executor.upstream.native_auth_headers(provider).await?;
    let downstream_body = response_metadata_request(body, downstream_model);
    let saved_reasoning = prepare_reasoning(body, advertised_thinking);
    let converted = responses_to_openai_chat(body, Some(upstream_model_id), &compaction_secret);
    restore_reasoning(body, saved_reasoning);
    let converted = converted?;
    let observation = record_provider_prefix(
        &executor.cache_shapes,
        provider.id(),
        catalog_slug,
        upstream_model_id,
        routing,
        &executor.usage_agent(headers),
        CacheShape::from_openai_chat(&converted.request),
    );
    let upstream = executor
        .upstream
        .send_provider_json(
            provider,
            ProviderProtocol::OpenAiChat,
            upstream_model_id,
            routing.map(|routing| routing.hash_key.as_str()),
            managed_native.as_ref(),
            converted.request,
        )
        .await?;
    let status = upstream.status();
    if !status.is_success() {
        return Err(crate::upstream::body::response_error(
            upstream,
            format!("provider {} chat completions endpoint", provider.id()),
        )
        .await?);
    }
    let upstream = observe_upstream_cache_usage(upstream.bytes_stream(), observation);
    let image_routes = executor.custom_image_routes(provider);
    Ok(if attempt_metadata.is_some() {
        map_openai_chat_sse_with_usage(
            upstream,
            downstream_body,
            converted.tool_names,
            image_routes,
            attempt_metadata,
        )
        .boxed()
    } else {
        map_openai_chat_sse(
            upstream,
            downstream_body,
            converted.tool_names,
            image_routes,
        )
        .boxed()
    })
}

#[allow(clippy::cognitive_complexity)]
async fn stream_openai_responses(
    ctx: ProviderRequestContext<'_>,
) -> Result<ResponseStream, GatewayError> {
    let ProviderRequestContext {
        executor,
        provider,
        upstream_model_id,
        catalog_slug,
        downstream_model,
        routing,
        body,
        advertised_thinking,
        headers,
        wire_policy,
        attempt_metadata,
        ..
    } = ctx;
    let managed_native = executor.upstream.native_auth_headers(provider).await?;
    let mut official_native = executor
        .upstream
        .official_account_headers(provider, headers)
        .await?;
    let saved_collaboration = crate::protocol::convert::collaboration::prepare_request(body, None)?;
    let plaintext_collaboration = saved_collaboration.active();
    let original_model = body
        .as_object_mut()
        .and_then(|fields| fields.remove("model"));
    let original_gemini_config = body
        .as_object_mut()
        .and_then(|fields| fields.remove("__mixin_gemini_generation_config"));
    let saved_reasoning = prepare_reasoning(body, advertised_thinking);
    body["model"] = Value::String(upstream_model_id.to_owned());
    let normalized_reasoning = if is_deepseek_responses_provider(provider, upstream_model_id) {
        normalize_portable_responses_reasoning(body)
    } else {
        Vec::new()
    };
    if !normalized_reasoning.is_empty() {
        tracing::debug!(
            provider_id = provider.id(),
            upstream_model_id,
            normalized_reasoning_items = normalized_reasoning.len(),
            "converted reasoning history to DeepSeek reasoning text"
        );
    }
    let observation = record_provider_prefix(
        &executor.cache_shapes,
        provider.id(),
        catalog_slug,
        upstream_model_id,
        routing,
        &executor.usage_agent(headers),
        CacheShape::from_openai_responses(body),
    );
    let request_body = std::mem::take(body);
    // Preserve native behavior for known-capable or unknown upstreams; never
    // learn by retrying a user turn. An explicit native limitation can be
    // bridged locally if the client actually uses its own discovery protocol.
    let bridge = if official_native.is_none()
        && provider
            .definition()
            .cached_models
            .iter()
            .any(|model| model.id == upstream_model_id && provider.bridges_client_search(model))
    {
        crate::protocol::convert::client_search::ResponsesSearch::prepare(
            &request_body,
            crate::upstream::uses_responses_lite(headers),
        )?
    } else {
        None
    };
    let (mut request_body, mut wire_body, search) = if let Some((wire, bridge)) = bridge {
        (Some(request_body), wire, Some(bridge))
    } else if let Some(native_headers) = official_native.as_mut() {
        let mut normalized =
            crate::upstream::normalize_official_responses_body(request_body.clone())?;
        let (affinity_headers, _) = crate::upstream::prepare_official_session_affinity(
            headers,
            &mut normalized,
            routing.map(|routing| routing.hash_key.as_str()),
        );
        if let Some(session) = affinity_headers.get(crate::provider::SESSION_HEADER) {
            native_headers.insert(crate::provider::SESSION_HEADER, session.clone());
        }
        crate::protocol::call_ids::Projection::apply(&mut normalized, None);
        (Some(request_body), normalized, None)
    } else {
        (None, request_body, None)
    };
    let metadata = crate::upstream::ProviderRequestMetadata {
        hash_key: routing.map(|route| route.hash_key.as_str()),
        context_key: routing.map(|route| route.context_hash_key.as_str()),
        user_agent: headers.get(axum::http::header::USER_AGENT),
    };
    // Custom endpoints may support cache keys without accepting new fields.
    // Scope an existing key on the wire only, including bridged search requests.
    let saved_cache_key = if official_native.is_none()
        && headers.contains_key(crate::gateway_access::DEVICE_HEADER)
        && let Some(key) = metadata.hash_key
        && let Some(field) = wire_body.get_mut("prompt_cache_key")
        && field.is_string()
    {
        Some(std::mem::replace(field, Value::String(key.to_owned())))
    } else {
        None
    };
    let (upstream, returned_wire_body) = executor
        .upstream
        .send_provider_json_retaining(
            provider,
            ProviderProtocol::OpenAiResponses,
            upstream_model_id,
            metadata,
            official_native.as_ref().or(managed_native.as_ref()),
            wire_body,
        )
        .await?;
    let mut wire_body = returned_wire_body;
    let upstream = if upstream.status() == reqwest::StatusCode::BAD_REQUEST
        && (wire_policy.retry_without_opaque_history || official_native.is_some())
    {
        let content_type = upstream
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .cloned();
        let error_text = crate::upstream::body::read_error_text(upstream).await?;
        // A session-affinity upstream may serve a thread from another backend
        // account than the one that encrypted its history; that account cannot
        // decrypt it. Replay once without the opaque items rather than fail
        // every turn.
        let mut retry_body = Value::Null;
        let dropped = if error_text.contains(INVALID_ENCRYPTED_CONTENT) {
            retry_body = if request_body.is_some() {
                std::mem::take(&mut wire_body)
            } else {
                wire_body.clone()
            };
            drop_opaque_history(&mut retry_body)
        } else {
            0
        };
        if dropped == 0 {
            Err(GatewayError::UpstreamStatus {
                status: reqwest::StatusCode::BAD_REQUEST,
                body: error_text,
                content_type,
                context: format!("provider {} responses endpoint", provider.id()),
            })
        } else {
            tracing::warn!(
                provider_id = provider.id(),
                upstream_model_id,
                dropped_items = dropped,
                "upstream could not decrypt replayed history; retrying without opaque items"
            );
            executor
                .upstream
                .send_provider_json_retaining(
                    provider,
                    ProviderProtocol::OpenAiResponses,
                    upstream_model_id,
                    metadata,
                    official_native.as_ref().or(managed_native.as_ref()),
                    retry_body,
                )
                .await
                .map(|(response, _)| response)
        }
    } else {
        Ok(upstream)
    };
    if request_body.is_none()
        && let Some(original) = saved_cache_key
    {
        wire_body["prompt_cache_key"] = original;
    }
    let mut request_body = request_body.take().unwrap_or(wire_body);
    restore_reasoning(&mut request_body, saved_reasoning);
    crate::protocol::convert::collaboration::restore_request(
        &mut request_body,
        saved_collaboration,
    );
    restore_portable_responses_reasoning(&mut request_body, normalized_reasoning);
    restore_optional_field(&mut request_body, "model", original_model);
    restore_optional_field(
        &mut request_body,
        "__mixin_gemini_generation_config",
        original_gemini_config,
    );
    *body = request_body;
    let upstream = upstream?;
    let status = upstream.status();
    if !status.is_success() {
        return Err(crate::upstream::body::response_error(
            upstream,
            format!("provider {} responses endpoint", provider.id()),
        )
        .await?);
    }
    let custom_timeout = upstream
        .extensions()
        .get::<crate::upstream::CustomResponsesTimeout>()
        .copied();
    // Only the custom Responses mapper stops at the first terminal frame.
    // Observe exactly what it consumes, even when a chunk has trailing events.
    let upstream = upstream.bytes_stream();
    let mut observation = observation;
    let upstream = if custom_timeout.is_some() {
        upstream.left_stream()
    } else {
        observe_upstream_cache_usage(upstream, observation.take()).right_stream()
    };
    let stream = map_responses_with_timeout(
        upstream,
        upstream_model_id.to_owned(),
        downstream_model.to_owned(),
        plaintext_collaboration,
        custom_timeout,
        attempt_metadata,
        observation,
    );
    Ok(match search {
        Some(search) => {
            super::responses::restore_client_search(stream, search, downstream_model.to_owned())
        }
        None => stream,
    })
}

const INVALID_ENCRYPTED_CONTENT: &str = "invalid_encrypted_content";
const UNREPLAYABLE_TOOL_OUTPUT: &str =
    "[Encrypted tool output could not be replayed on this upstream account.]";

/// Removes upstream-encrypted reasoning items and encrypted tool-output parts
/// from `input`. Returns how many were removed.
fn drop_opaque_history(body: &mut Value) -> usize {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return 0;
    };
    let before = input.len();
    input.retain(|item| {
        item.get("type").and_then(Value::as_str) != Some("reasoning")
            || item.get("encrypted_content").is_none()
    });
    let mut dropped = before - input.len();
    for item in input.iter_mut() {
        let Some(parts) = item.get_mut("output").and_then(Value::as_array_mut) else {
            continue;
        };
        let parts_before = parts.len();
        parts.retain(|part| part.get("type").and_then(Value::as_str) != Some("encrypted_content"));
        dropped += parts_before - parts.len();
        if parts.is_empty() && parts_before > 0 {
            item["output"] = Value::String(UNREPLAYABLE_TOOL_OUTPUT.to_owned());
        }
    }
    dropped
}

fn is_deepseek_responses_provider(provider: &ProviderRuntime, upstream_model_id: &str) -> bool {
    provider.definition().preset_id.as_deref() == Some("deepseek")
        || provider.api_url_for_model(upstream_model_id).host_str() == Some("api.deepseek.com")
}

/// DeepSeek's stateless Responses API accepts reasoning history as plain
/// `reasoning_text` and rejects tool continuations that only carry another
/// provider's opaque state. Recover Mixin-owned thinking tokens and use the
/// visible summary when a native opaque item has no readable content.
struct PortableReasoningRestore {
    index: usize,
    content: Option<Value>,
    encrypted_content: Option<Value>,
    summary: Option<Value>,
}

fn normalize_portable_responses_reasoning(body: &mut Value) -> Vec<PortableReasoningRestore> {
    const UNAVAILABLE_REASONING: &str =
        "[Reasoning from a different provider was not exposed in plaintext.]";
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return Vec::new();
    };
    let mut normalized = Vec::new();
    for (index, item) in input.iter_mut().enumerate() {
        if item.get("type").and_then(Value::as_str) != Some("reasoning") {
            continue;
        }
        let text =
            portable_reasoning_text(item).unwrap_or_else(|| UNAVAILABLE_REASONING.to_owned());
        let Some(fields) = item.as_object_mut() else {
            continue;
        };
        let original_content = fields.remove("content");
        let encrypted_content = fields.remove("encrypted_content");
        let summary = fields.remove("summary");
        item["content"] = json!([{"type": "reasoning_text", "text": text}]);
        normalized.push(PortableReasoningRestore {
            index,
            content: original_content,
            encrypted_content,
            summary,
        });
    }
    normalized
}

fn restore_portable_responses_reasoning(
    body: &mut Value,
    normalized: Vec<PortableReasoningRestore>,
) {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return;
    };
    for restored in normalized {
        let Some(fields) = input.get_mut(restored.index).and_then(Value::as_object_mut) else {
            continue;
        };
        restore_optional_field_in_map(fields, "content", restored.content);
        restore_optional_field_in_map(fields, "encrypted_content", restored.encrypted_content);
        restore_optional_field_in_map(fields, "summary", restored.summary);
    }
}

fn restore_optional_field(body: &mut Value, key: &str, value: Option<Value>) {
    if let Some(fields) = body.as_object_mut() {
        restore_optional_field_in_map(fields, key, value);
    }
}

fn restore_optional_field_in_map(
    fields: &mut serde_json::Map<String, Value>,
    key: &str,
    value: Option<Value>,
) {
    match value {
        Some(value) => {
            fields.insert(key.to_owned(), value);
        }
        None => {
            fields.remove(key);
        }
    }
}

fn portable_reasoning_text(item: &Value) -> Option<String> {
    let content_text = match item.get("content") {
        Some(Value::String(text)) if !text.is_empty() => Some(text.to_owned()),
        Some(Value::Array(parts)) => {
            let text = parts
                .iter()
                .filter(|part| {
                    matches!(
                        part.get("type").and_then(Value::as_str),
                        Some("reasoning_text" | "summary_text" | "text")
                    )
                })
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    };
    content_text
        .or_else(|| {
            item.get("encrypted_content")
                .and_then(Value::as_str)
                .and_then(gateway_thinking_text)
        })
        .or_else(|| {
            let text = item
                .get("summary")
                .and_then(Value::as_array)?
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("summary_text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then_some(text)
        })
}

fn build_gemini_payload(
    provider: &ProviderRuntime,
    upstream_model_id: &str,
    mut request: Value,
    resume: bool,
) -> Value {
    if provider.uses_code_assist_oauth() {
        return json!({
            "project": "",
            "model": upstream_model_id,
            "user_prompt_id": uuid::Uuid::new_v4().to_string(),
            "request": request,
        });
    }
    let api_url = provider.api_url_for_model(upstream_model_id);
    let internal = api_url.path().contains("/v1internal:");
    // AGY's private endpoint rejects mixed tools even with the public API flag.
    // Preserve client functions; native Google Search requires a separate request.
    if (resume || internal)
        && provider.definition().preset_id.as_deref() == Some("agy")
        && let Some(tools) = request.get_mut("tools").and_then(Value::as_array_mut)
        && tools
            .iter()
            .any(|tool| tool.get("functionDeclarations").is_some())
        && tools.iter().any(|tool| tool.get("googleSearch").is_some())
    {
        tools.retain(|tool| tool.get("googleSearch").is_none());
        if let Some(request) = request.as_object_mut() {
            request.remove("toolConfig");
        }
        tracing::warn!(
            provider_id = provider.id(),
            model = upstream_model_id,
            "AGY native Google Search omitted from mixed-tool request; function tools preserved"
        );
    }
    if internal && !resume {
        json!({
            "project": "aicode-consumers",
            "model": upstream_model_id,
            "requestType": "agent",
            "userAgent": "antigravity",
            "requestId": format!("agent/{}", uuid::Uuid::new_v4()),
            "request": request
        })
    } else {
        request
    }
}

async fn stream_gemini(ctx: ProviderRequestContext<'_>) -> Result<ResponseStream, GatewayError> {
    let ProviderRequestContext {
        executor,
        provider,
        upstream_model_id,
        catalog_slug,
        downstream_model,
        routing,
        body,
        advertised_thinking,
        headers,
        wire_policy,
        track_warmup,
        attempt_metadata,
        ..
    } = ctx;
    let needs_max_tokens = body.get("max_output_tokens").is_none();
    let saved_reasoning = prepare_reasoning(body, advertised_thinking);
    if needs_max_tokens {
        body["max_output_tokens"] = json!(
            provider
                .model_max_output_tokens(upstream_model_id)
                .unwrap_or(executor.config.default_max_tokens)
        );
    }
    let converted = convert_to_gemini(body, Some(upstream_model_id), executor.gemini_ingress);
    restore_reasoning(body, saved_reasoning);
    if needs_max_tokens && let Some(object) = body.as_object_mut() {
        object.remove("max_output_tokens");
    }
    let converted = converted?;
    let downstream_body = response_metadata_request(body, downstream_model);
    let effort = body
        .pointer("/reasoning/effort")
        .and_then(Value::as_str)
        .filter(|_| advertised_thinking != Some(false));
    let cli_transport = wire_policy.resume_conversation;
    let request = if cli_transport {
        validate_agy_cli_request(body, &converted.request)?;
        converted.request
    } else {
        build_gemini_payload(provider, upstream_model_id, converted.request, false)
    };
    let started_at = Instant::now();
    let transport = if cli_transport {
        super::warmup::AgyWarmupTransport::Cli
    } else {
        super::warmup::AgyWarmupTransport::Http
    };
    let real_request = if track_warmup {
        executor.warmup.note_agy(
            provider.id(),
            routing.map(|routing| routing.session_id.as_str()),
            upstream_model_id,
            super::warmup::AgyWarmupRequest {
                request: request.clone(),
                effort,
                transport,
            },
            started_at,
        )
    } else {
        None
    };
    let observation = record_provider_prefix(
        &executor.cache_shapes,
        provider.id(),
        catalog_slug,
        upstream_model_id,
        routing,
        &executor.usage_agent(headers),
        CacheShape::from_gemini(request.get("request").unwrap_or(&request)),
    );
    let upstream = if cli_transport {
        executor
            .upstream
            .send_resumed_gemini(
                provider,
                upstream_model_id,
                request,
                effort,
                routing.map(|routing| routing.session_id.as_str()),
            )
            .await?
    } else {
        executor
            .upstream
            .send_gemini_http(
                provider,
                upstream_model_id,
                routing.map(|routing| routing.hash_key.as_str()),
                request,
            )
            .await?
            .bytes_stream()
            .boxed()
    };
    let response = map_gemini_sse_with_image_routes(
        observe_upstream_cache_usage(upstream, observation),
        downstream_body,
        converted.tool_names,
        executor.custom_image_routes(provider),
        attempt_metadata,
    )
    .boxed();
    Ok(executor.warmup.track_real_stream(response, real_request))
}

/// Generation options the personal Antigravity CLI decides itself. The CLI
/// has no switch for them, so reject them instead of dropping them silently.
fn validate_agy_cli_request(body: &Value, converted: &Value) -> Result<(), GatewayError> {
    let mut unsupported = Vec::new();
    // Clients routinely send an output cap; the CLI owns the real budget, so
    // the cap is accepted as advisory instead of rejecting the whole turn.
    for key in ["temperature", "top_p", "top_k"] {
        if body.get(key).is_some_and(|value| !value.is_null()) {
            unsupported.push(key);
        }
    }
    if converted["generationConfig"]
        .get("responseMimeType")
        .is_some_and(|value| !value.is_null())
    {
        unsupported.push("responseMimeType");
    }
    if let Some(config) = body
        .get("__mixin_gemini_generation_config")
        .and_then(Value::as_object)
        && config.iter().any(|(key, value)| {
            !value.is_null()
                && !matches!(
                    key.as_str(),
                    "thinkingConfig" | "candidateCount" | "maxOutputTokens"
                )
        })
    {
        unsupported.push("generationConfig");
    }
    unsupported.sort_unstable();
    unsupported.dedup();
    if unsupported.is_empty() {
        return Ok(());
    }
    Err(GatewayError::BadRequest(format!(
        "the personal Antigravity CLI chooses its own generation options; unsupported: {}",
        unsupported.join(", ")
    )))
}

fn response_metadata_request(body: &Value, downstream_model: &str) -> Value {
    const RESPONSE_FIELDS: &[&str] = &[
        "instructions",
        "max_output_tokens",
        "parallel_tool_calls",
        "previous_response_id",
        "reasoning",
        "store",
        "temperature",
        "text",
        "tool_choice",
        "tools",
        "top_p",
        "truncation",
        "user",
        "metadata",
    ];
    let mut request = serde_json::Map::with_capacity(RESPONSE_FIELDS.len() + 1);
    request.insert(
        "model".to_owned(),
        Value::String(downstream_model.to_owned()),
    );
    for &field in RESPONSE_FIELDS {
        if let Some(value) = body.get(field) {
            request.insert(field.to_owned(), value.clone());
        }
    }
    Value::Object(request)
}

fn upstream_reasoning(body: &Value, advertised_thinking: Option<bool>) -> Option<Cow<'_, Value>> {
    if advertised_thinking == Some(false) {
        return None;
    }
    let reasoning = body.get("reasoning")?;
    if reasoning.get("effort").and_then(Value::as_str) == Some("ultra") {
        let mut normalized = reasoning.clone();
        normalized["effort"] = Value::String("max".to_owned());
        Some(Cow::Owned(normalized))
    } else {
        Some(Cow::Borrowed(reasoning))
    }
}

enum ReasoningRestore {
    Removed(Value),
    Effort(Value),
}

fn prepare_reasoning(body: &mut Value, advertised: Option<bool>) -> Option<ReasoningRestore> {
    if advertised == Some(false) {
        return body
            .as_object_mut()?
            .remove("reasoning")
            .map(ReasoningRestore::Removed);
    }
    let effort = body.pointer_mut("/reasoning/effort")?;
    if effort.as_str() != Some("ultra") {
        return None;
    }
    Some(ReasoningRestore::Effort(std::mem::replace(
        effort,
        Value::String("max".to_owned()),
    )))
}

fn restore_reasoning(body: &mut Value, original: Option<ReasoningRestore>) {
    match original {
        Some(ReasoningRestore::Removed(reasoning)) => body["reasoning"] = reasoning,
        Some(ReasoningRestore::Effort(effort)) => body["reasoning"]["effort"] = effort,
        None => {}
    }
}

/// Short ledger summary of failed attempts, including a full local worker
/// pool. Validation errors happen before an attempt and stay out of the ledger.
pub(crate) fn upstream_failure_reason(error: &GatewayError) -> Option<String> {
    match error {
        GatewayError::UpstreamStatus { .. } if is_local_limit(error) => {
            Some(safe_error_kind(error).to_owned())
        }
        GatewayError::UpstreamStatus { status, .. } => Some(format!("HTTP {}", status.as_u16())),
        GatewayError::Upstream(_) => Some("upstream error".to_owned()),
        GatewayError::Other(inner) if inner.is::<crate::error::UpstreamReported>() => {
            Some("upstream error".to_owned())
        }
        GatewayError::Http(error) if error.is_timeout() => Some("upstream timeout".to_owned()),
        GatewayError::Http(_) => Some("upstream connection failed".to_owned()),
        _ => None,
    }
}
