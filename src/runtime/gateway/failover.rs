//! Explicit model failover. A configured `FailoverRoute` retries a request
//! against the next model when the current one fails before producing any
//! output, including errors reported inside an already started stream, or
//! when no output arrives within `FIRST_OUTPUT_TIMEOUT`. The last model gets
//! no timeout and its errors pass through. Every switch is logged and announced to the
//! client as a reasoning summary event; fallbacks never cascade.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::{GatewayExecutor, RequestPlan, ResolvedModelRoute};
use crate::config::{
    FailoverActivity, FailoverRoute, FailoverSwitch, load_failover_activity, save_failover_activity,
};
use crate::error::GatewayError;
use crate::protocol::ResponseStream;
use crate::protocol::sse::{SseDecoder, encode_event, event_contains_response_metadata};

/// How long a non-final model may take to produce its first output.
const FIRST_OUTPUT_TIMEOUT: Duration = Duration::from_secs(30);

const STATUS_ITEM_ID: &str = "failover_status";

/// A hint, not a ban: the configured order is always the fallback. Entries
/// are keyed only by configured route; using a hint does not extend its life.
#[derive(Default)]
pub(super) struct RecentFallbacks(Mutex<BTreeMap<String, (usize, Instant)>>);

impl RecentFallbacks {
    pub(super) fn preferred(&self, entry: &str) -> Option<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(entry)
            .filter(|(_, since)| since.elapsed() < Duration::from_secs(10))
            .map(|(slot, _)| *slot)
    }

    pub(super) fn forget(&self, entry: &str, slot: usize) {
        let mut hints = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if hints.get(entry).is_some_and(|(old, _)| *old == slot) {
            hints.remove(entry);
        }
    }

    pub(super) fn on_completion(
        self: &Arc<Self>,
        stream: ResponseStream,
        entry: String,
        slot: usize,
    ) -> ResponseStream {
        let hints = Arc::clone(self);
        let mut observe = Some((SseDecoder::default(), entry));
        let mut output = false;
        stream
            .inspect(move |item| {
                let Ok(bytes) = item.as_ref() else { return };
                let Some((decoder, _)) = observe.as_mut() else {
                    return;
                };
                // Observation must not buffer unbounded frames or delay the final upstream.
                if decoder.remaining().len().saturating_add(bytes.len()) > 1024 * 1024 {
                    observe = None;
                    return;
                }
                for event in decoder.push(bytes) {
                    if output
                        && event.event.as_deref().is_some_and(|kind| {
                            !matches!(kind, "message" | "error")
                                && !event_contains_response_metadata(kind)
                        })
                    {
                        continue;
                    }
                    let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
                        continue;
                    };
                    if super::cache_shape::stream_failure(&value).is_some()
                        || value["type"] == "response.incomplete"
                    {
                        observe = None;
                        return;
                    }
                    output |= super::cache_shape::contains_output_delta(&value);
                    if value["type"] == "response.completed" {
                        let answered = output
                            || value
                                .pointer("/response/output")
                                .and_then(Value::as_array)
                                .is_some_and(|items| !items.is_empty());
                        if let Some((_, entry)) = observe.take()
                            && answered
                        {
                            hints
                                .0
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .insert(entry, (slot, Instant::now()));
                        }
                        return;
                    }
                }
            })
            .boxed()
    }
}

/// Request/credential errors may fall back as before but cannot steer the next request.
pub(super) fn temporary_error(error: &GatewayError) -> bool {
    match error {
        GatewayError::UpstreamStatus { status, .. } => {
            status.is_server_error() || matches!(status.as_u16(), 408 | 429)
        }
        GatewayError::Http(error) => error.is_timeout() || error.is_connect() || error.is_body(),
        GatewayError::Upstream(_) => true,
        _ => false,
    }
}

pub(super) fn route_for<'a>(
    routes: &'a [FailoverRoute],
    executor: &GatewayExecutor,
    provider_id: &str,
    upstream_model_id: &str,
    requested: Option<&str>,
) -> Option<&'a FailoverRoute> {
    if routes.is_empty() {
        return None;
    }
    if let Some(id) = requested.and_then(|model| {
        model
            .strip_prefix(crate::config::FUSION_MODEL_PREFIX)
            .or_else(|| model.strip_prefix(crate::config::LEGACY_FUSION_MODEL_PREFIX))
    }) {
        return routes.iter().find(|route| route.id.as_deref() == Some(id));
    }
    routes.iter().find(|route| {
        route.id.is_none()
            && matches!(
                executor.resolve_model_reference(&route.source),
                Ok(ResolvedModelRoute::Provider { provider_id: source, upstream_model_id: model, .. })
                    if source == provider_id && model == upstream_model_id
            )
    })
}

/// Settle one attempt. The last model passes through as is; earlier models
/// must produce output (or finish) within `FIRST_OUTPUT_TIMEOUT` without an
/// error, otherwise the attempt fails so the next model is tried.
pub(super) async fn settle(
    attempt: Result<(ResponseStream, Value), GatewayError>,
    last: bool,
) -> Result<(ResponseStream, Value), GatewayError> {
    let (stream, body) = attempt?;
    if last {
        return Ok((stream, body));
    }
    Ok((first_output(stream).await?, body))
}

/// Wait for the first output delta, a terminal event, or a stream failure,
/// then replay the buffered bytes ahead of the rest of the stream.
async fn first_output(mut stream: ResponseStream) -> Result<ResponseStream, GatewayError> {
    let mut seen: Vec<Bytes> = Vec::new();
    let wait = async {
        let mut decoder = SseDecoder::default();
        while let Some(item) = stream.next().await {
            let chunk = match item {
                Ok(chunk) => chunk,
                Err(never) => match never {},
            };
            let events = decoder.push(&chunk);
            seen.push(chunk);
            for event in events {
                let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
                    continue;
                };
                if let Some(message) = super::cache_shape::stream_failure(&value) {
                    return Err(GatewayError::Upstream(message));
                }
                let terminal = matches!(
                    value.get("type").and_then(Value::as_str),
                    Some("response.completed" | "response.incomplete")
                );
                if terminal || super::cache_shape::contains_output_delta(&value) {
                    return Ok(());
                }
            }
        }
        Err(GatewayError::Upstream(
            "stream ended before output".to_owned(),
        ))
    };
    match tokio::time::timeout(FIRST_OUTPUT_TIMEOUT, wait).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(error),
        Err(_) => {
            return Err(GatewayError::Upstream(format!(
                "no output within {}s",
                FIRST_OUTPUT_TIMEOUT.as_secs()
            )));
        }
    }
    let buffered = futures_util::stream::iter(seen.into_iter().map(Ok::<Bytes, Infallible>));
    Ok(buffered.chain(stream).boxed())
}

static ACTIVITY: LazyLock<Mutex<BTreeMap<String, FailoverActivity>>> = LazyLock::new(|| {
    Mutex::new(load_failover_activity().unwrap_or_else(|error| {
        tracing::warn!(error = %error, "failed to load failover activity");
        BTreeMap::new()
    }))
});

/// Remember which model answered a failover route. The file is rewritten only
/// when the answering model changes or a switch happened.
pub(super) async fn record(source: String, served: Option<String>, switch: Option<FailoverSwitch>) {
    if let Err(error) = tokio::task::spawn_blocking(move || {
        let mut activity = ACTIVITY.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = activity.entry(source).or_default();
        if switch.is_none() && entry.at_ms != 0 && entry.served == served {
            return;
        }
        let now = crate::usage::unix_millis();
        if entry.served != served || entry.at_ms == 0 {
            entry.served = served;
            entry.at_ms = now;
        }
        if let Some(switch) = switch {
            entry.last_switch = Some(switch);
        }
        // Retain a bounded history when routes are renamed or removed.
        if activity.len() > 256
            && let Some(oldest) = activity
                .iter()
                .min_by_key(|(_, entry)| entry.at_ms)
                .map(|(key, _)| key.clone())
        {
            activity.remove(&oldest);
        }
        if let Err(error) = save_failover_activity(&activity) {
            tracing::warn!(error = %error, "failed to save failover activity");
        }
    })
    .await
    {
        tracing::warn!(error = %error, "failover activity writer failed");
    }
}

/// Describe a switch away from the source model.
pub(super) fn switch(
    failed: Vec<String>,
    served: Option<&str>,
    cause: &GatewayError,
) -> FailoverSwitch {
    FailoverSwitch {
        at_ms: crate::usage::unix_millis(),
        failed,
        served: served.map(str::to_owned),
        reason: reason(cause),
    }
}

fn reason(error: &GatewayError) -> String {
    match error {
        GatewayError::UpstreamStatus { status, .. } => status.to_string(),
        GatewayError::Http(error) if error.is_timeout() => "timeout".to_owned(),
        GatewayError::Http(_) => "connection error".to_owned(),
        other => other.to_string(),
    }
}

/// Build the plan for one fallback reference from the untouched request body.
pub(super) fn fallback_plan(
    executor: &GatewayExecutor,
    fallback: &str,
    mut body: Value,
    primary: &RequestPlan,
    headers: &HeaderMap,
) -> Result<RequestPlan, GatewayError> {
    let downstream_model = primary
        .downstream_model
        .clone()
        .or_else(|| body.get("model").and_then(Value::as_str).map(str::to_owned));
    let route = executor.resolve_model_reference(fallback)?;
    let routing = super::stable_session_routing(headers, &body)?;
    let native = if let Some((_, model)) = route.native_responses() {
        body["model"] = Value::String(model.to_owned());
        body["store"] = Value::Bool(false);
        if let Some(fields) = body.as_object_mut() {
            fields.remove("max_output_tokens");
        }
        None
    } else {
        body["model"] = Value::String(fallback.to_owned());
        primary.native_messages.clone().filter(|_| {
            executor
                .resolved_provider_model(fallback)
                .is_ok_and(|resolved| {
                    resolved
                        .provider
                        .endpoint_for_model(resolved.upstream_model_id)
                        .protocol
                        == crate::provider::ProviderProtocol::AnthropicMessages
                })
        })
    };
    let mut plan = RequestPlan::from_route(route, body, routing, downstream_model)?;
    plan.native_messages = native;
    Ok(plan)
}

/// Prefix the fallback stream with a visible status line.
pub(super) fn announce(
    stream: ResponseStream,
    source: &str,
    fallback: &str,
    error: &GatewayError,
) -> Result<ResponseStream, GatewayError> {
    let delta = format!(
        "Failover: {source} failed ({}), answering with {fallback}.\n\n",
        reason(error)
    );
    let event = encode_event(
        "response.reasoning_summary_text.delta",
        &json!({
            "type": "response.reasoning_summary_text.delta",
            "item_id": STATUS_ITEM_ID,
            "output_index": 0,
            "summary_index": 0,
            "delta": delta,
            "model": fallback,
        }),
    )?;
    let status = futures_util::stream::once(async move { Ok::<Bytes, Infallible>(event) });
    Ok(status.chain(stream).boxed())
}
