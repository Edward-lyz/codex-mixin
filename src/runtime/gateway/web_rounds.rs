//! Explicit Responses-only opt-in to gateway-managed web tools.
use std::{collections::BTreeSet, convert::Infallible, io};

use axum::http::HeaderMap;
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::context_loop::{
    ContextEvents, is_client_action, normalized_call, tool_arguments, tool_output_item,
    web_tool_call,
};
use super::{GatewayExecutor, RequestPlan, ResolvedModelRoute};
use crate::error::GatewayError;
use crate::plugin_host::tools::PluginTools;
use crate::protocol::{ResponseStream, sse::SseDecoder};

const UNAVAILABLE: &str = "selected system web tool is unavailable";
const SEARCH: &str = "mixin_web_search";
const FETCH: &str = "mixin_web_fetch";
// Bound tool executions and the number of model rounds created by one request.
const MAX_WEB_CALLS: usize = 4;
// Search replies are retained only in this turn's in-memory continuation.
const MAX_REPLAY_BYTES: usize = 2 * 1024 * 1024;
const COUNTERS: [&str; 5] = [
    "/input_tokens",
    "/output_tokens",
    "/total_tokens",
    "/input_tokens_details/cached_tokens",
    "/output_tokens_details/reasoning_tokens",
];

fn web_name(kind: &str) -> Option<&'static str> {
    match kind {
        SEARCH => Some(SEARCH),
        FETCH => Some(FETCH),
        _ => None,
    }
}

pub(crate) fn requested(body: &Value) -> bool {
    body["tools"].as_array().is_some_and(|tools| {
        tools
            .iter()
            .any(|tool| tool["type"].as_str().and_then(web_name).is_some())
    })
}

pub(crate) async fn stream(
    executor: &GatewayExecutor,
    mut plan: RequestPlan,
    headers: &HeaderMap,
    tools: PluginTools,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<ResponseStream, GatewayError> {
    if executor.context_required(&plan.body)
        || plan.body["input"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(crate::context::checkpoint::is_checkpoint_item)
        })
    {
        return Err(GatewayError::BadRequest(
            "system web tools require a request without context checkpoint processing".into(),
        ));
    }
    if protected_route(executor, &plan) {
        return Err(GatewayError::Forbidden(
            "system web tools cannot dispatch text from a protected model route".into(),
        ));
    }
    let catalog = tools
        .list()
        .await
        .map_err(|_| GatewayError::Upstream(UNAVAILABLE.into()))?;
    let choices = catalog["tools"]
        .as_array()
        .ok_or_else(|| GatewayError::Upstream(UNAVAILABLE.into()))?;
    let names = prepare(&mut plan.body, choices)?;
    if !fits_replay(&plan.body) {
        return Err(GatewayError::PayloadTooLarge);
    }
    let mut template = plan.body.clone();
    let (first, _) = executor.send_round(&mut plan, headers).await?;
    let executor = executor.clone();
    let headers = headers.clone();
    Ok(async_stream::stream! {
        let _permit = permit;
        let mut client = ContextEvents::for_web(names.clone());
        let mut upstream = first;
        let mut calls_left = MAX_WEB_CALLS;
        let mut replay_bytes = 0;
        let mut took_last_round = false;
        let mut seen_calls = BTreeSet::new();
        let mut usage = [0u64; COUNTERS.len()];
        loop {
            client.begin_round();
            let mut decoder = SseDecoder::default();
            let mut completed = None;
            while completed.is_none() {
                let Some(Ok(chunk)) = upstream.next().await else { break; };
                if decoder.remaining().len().saturating_add(chunk.len()) > MAX_REPLAY_BYTES {
                    yield Ok(client.failure(&template, "system web response frame exceeds its limit".into()));
                    return;
                }
                for mut event in decoder.push(&chunk) {
                    let Ok(mut payload) = serde_json::from_str::<Value>(&event.data) else { continue; };
                    if matches!(event.event.as_deref(), None | Some("message")) {
                        event.event = payload["type"].as_str().map(str::to_owned);
                    }
                    if event.event.as_deref() == Some("response.completed") {
                        completed = payload.get_mut("response").map(Value::take);
                        break;
                    }
                    match client.render(&event, payload, &template) {
                        Ok(Some(bytes)) => yield Ok::<_, Infallible>(bytes),
                        Ok(None) => {},
                        Err(error) => {
                            yield Ok(client.failure(&template, error.to_string()));
                            return;
                        }
                    }
                    if matches!(event.event.as_deref(), Some("response.failed" | "response.incomplete" | "error")) {
                        return;
                    }
                }
            }
            let Some(mut completed) = completed else {
                yield Ok(client.failure(&template, "system web upstream ended with no final response".into()));
                return;
            };
            if let Err(error) = std::mem::take(&mut client.round_output).fill(&mut completed) {
                yield Ok(client.failure(&template, error.to_string()));
                return;
            }
            add_usage(&mut usage, &completed["usage"]);
            let output = completed.get_mut("output").and_then(Value::as_array_mut)
                .map(std::mem::take).unwrap_or_default();
            let calls: Vec<_> = output.iter().filter(|item| web_tool_call(item, &names)).collect();
            if calls.is_empty() {
                for (field, total) in COUNTERS.into_iter().zip(usage) {
                    if let Some(value) = completed["usage"].pointer_mut(field) {
                        *value = json!(total);
                    }
                }
                client.output.extend(output);
                client.complete(&mut completed, &template);
                for (name, action) in std::mem::take(&mut client.pending_actions) {
                    match client.encode(name.as_deref(), action) {
                        Ok(bytes) => yield Ok(bytes),
                        Err(error) => { yield Ok(client.failure(&template, error.to_string())); return; }
                    }
                }
                match client.encode(Some("response.completed"), json!({"type":"response.completed","response":completed})) {
                    Ok(bytes) => yield Ok(bytes),
                    Err(error) => yield Ok(client.failure(&template, error.to_string())),
                }
                return;
            }
            if took_last_round || calls.len() > calls_left ||
                output.iter().any(|item| !web_tool_call(item, &names) && is_client_action(item))
            {
                yield Ok(client.failure(&template, "system web call limit or mixed tool actions".into()));
                return;
            }
            calls_left -= calls.len();
            let mut results = Vec::new();
            if protected_route(&executor, &plan) {
                yield Ok(client.failure(&template, "system web route is now protected".into()));
                return;
            }
            for call in calls {
                let Some(id) = call["call_id"].as_str().filter(|id| !id.is_empty() && id.len()<=128) else {
                    yield Ok(client.failure(&template, "system web call has no valid id".into()));
                    return;
                };
                if !seen_calls.insert(id.to_owned()) {
                    yield Ok(client.failure(&template, "duplicate system web call id".into()));
                    return;
                }
                let name = call["name"].as_str().and_then(|name| name.strip_prefix("mixin_")).unwrap_or_default();
                let content = call_result(&tools, name, tool_arguments(call)).await;
                replay_bytes += content.len();
                if replay_bytes > MAX_REPLAY_BYTES {
                    yield Ok(client.failure(&template, "system web replay exceeds its limit".into()));
                    return;
                }
                results.push(tool_output_item(&normalized_call(call,id), content));
            }
            client.output.extend(output.iter().filter(|item| !web_tool_call(item, &names)).cloned());
            let Some(input) = template["input"].as_array_mut() else { return; };
            input.extend(output);
            input.extend(results);
            if calls_left == 0 {
                took_last_round = true;
                if let Some(declarations) = template["tools"].as_array_mut() {
                    declarations.retain(|tool| tool["name"].as_str().is_none_or(|name| !names.contains(&name)));
                }
                template["tool_choice"] = Value::String("none".into());
            }
            if protected_route(&executor, &plan) {
                yield Ok(client.failure(&template, "system web route is now protected".into()));
                return;
            }
            if !fits_replay(&template) {
                yield Ok(client.failure(&template, "system web replay exceeds its limit".into()));
                return;
            }
            plan.body = template.clone();
            match executor.send_round(&mut plan, &headers).await {
                Ok((next, _)) => upstream = next,
                Err(_) => {
                    tracing::warn!("system web continuation failed");
                    yield Ok(client.failure(&template, "system web continuation failed".into()));
                    return;
                }
            }
        }
    }.boxed())
}

fn fits_replay(body: &Value) -> bool {
    struct BytesLeft(usize);
    impl io::Write for BytesLeft {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| io::Error::other("system web replay size exceeded"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(BytesLeft(MAX_REPLAY_BYTES), body).is_ok()
}

fn add_usage(totals: &mut [u64; COUNTERS.len()], reported: &Value) {
    for (field, total) in COUNTERS.into_iter().zip(totals) {
        if let Some(value) = reported.pointer(field).and_then(Value::as_u64) {
            *total = total.saturating_add(value);
        }
    }
}

fn prepare(body: &mut Value, choices: &[Value]) -> Result<Vec<&'static str>, GatewayError> {
    if body["previous_response_id"].is_string() || body["store"] == true {
        return Err(GatewayError::BadRequest(
            "system web tools require complete input and store=false".into(),
        ));
    }
    let mut names = Vec::new();
    let declarations = body["tools"]
        .as_array_mut()
        .ok_or_else(|| GatewayError::BadRequest("expected Responses tools".into()))?;
    for tool in declarations {
        let Some(name) = tool["type"].as_str().and_then(web_name) else {
            if [tool.get("name"), tool.pointer("/function/name")]
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|name| web_name(name).is_some())
            {
                return Err(GatewayError::BadRequest(
                    "reserved system web tool name".into(),
                ));
            }
            continue;
        };
        if names.contains(&name)
            || tool
                .as_object()
                .is_none_or(|definition| definition.len() != 1)
        {
            return Err(GatewayError::BadRequest(
                "invalid system web tool declaration".into(),
            ));
        }
        let selected = choices
            .iter()
            .find(|choice| choice["name"].as_str() == name.strip_prefix("mixin_"))
            .ok_or_else(|| GatewayError::BadRequest(UNAVAILABLE.into()))?;
        *tool = json!({"type":"function","name":name,"description":selected["description"],
            "parameters":selected["inputSchema"]});
        names.push(name);
    }
    let input = body
        .get_mut("input")
        .ok_or_else(|| GatewayError::BadRequest("missing input".into()))?;
    if let Some(text) = input.as_str() {
        *input = json!([{"type":"message","role":"user","content":text}]);
    }
    if input
        .as_array()
        .is_none_or(|items| items.iter().any(|item| web_tool_call(item, &names)))
    {
        return Err(GatewayError::BadRequest(
            "invalid system web replay input".into(),
        ));
    }
    body["store"] = Value::Bool(false);
    Ok(names)
}

async fn call_result(tools: &PluginTools, name: &str, arguments: Value) -> String {
    match tools.call(name, arguments).await {
        Ok(Some(result)) if result["isError"] != true => result["structuredContent"].to_string(),
        _ => json!({"error":"system web tool failed or is unavailable"}).to_string(),
    }
}

fn protected_route(executor: &GatewayExecutor, plan: &RequestPlan) -> bool {
    let target = &plan.target;
    if executor.plugins.redacts(&target.provider_id) {
        return true;
    }
    super::failover::route_for(
        &executor.config.failover_routes, executor, &target.provider_id, &target.upstream_model_id,
        target.failover_entry.as_deref(), plan.downstream_model.as_deref(),
    ).is_some_and(|route| route.fallbacks.iter().any(|model| {
        matches!(executor.resolve_model_reference(model),
            Ok(ResolvedModelRoute::Provider { provider_id, .. }) if executor.plugins.redacts(&provider_id))
    }))
}
