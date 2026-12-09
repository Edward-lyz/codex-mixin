//! Explicit model failover. A configured `FailoverRoute` retries a request
//! against the next model when the current one fails before producing any
//! output, including errors reported inside an already started stream, or
//! when no output arrives within `FIRST_OUTPUT_TIMEOUT`. The last model gets
//! no timeout and its errors pass through. Every switch is logged and announced to the
//! client as a reasoning summary event; fallbacks never cascade.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::{GatewayExecutor, RequestPlan, ResolvedModelRoute};
use crate::config::{
    FailoverActivity, FailoverRoute, FailoverSwitch, load_failover_activity, save_failover_activity,
};
use crate::error::{GatewayError, QuotaExhaustion};
use crate::protocol::ResponseStream;
use crate::protocol::sse::{SseDecoder, encode_event};

/// How long a non-final model may take to produce its first output.
const FIRST_OUTPUT_TIMEOUT: Duration = Duration::from_secs(30);

const DEFAULT_QUOTA_COOLDOWN: Duration = Duration::from_secs(5 * 60);
const MAX_QUOTA_COOLDOWN: Duration = Duration::from_secs(31 * 24 * 3600);
const MAX_WITNESS_FRAME_BYTES: usize = 1024 * 1024;
const STATUS_ITEM_ID: &str = "failover_status";

pub(super) fn route_for<'a>(
    routes: &'a [FailoverRoute],
    executor: &GatewayExecutor,
    provider_id: &str,
    upstream_model_id: &str,
    requested: Option<&str>,
) -> Option<(usize, &'a FailoverRoute)> {
    if routes.is_empty() {
        return None;
    }
    if let Some(id) = requested.and_then(|model| {
        model
            .strip_prefix(crate::config::FUSION_MODEL_PREFIX)
            .or_else(|| model.strip_prefix(crate::config::LEGACY_FUSION_MODEL_PREFIX))
    }) {
        return routes
            .iter()
            .enumerate()
            .find(|(_, route)| route.id.as_deref() == Some(id));
    }
    routes.iter().enumerate().find(|(_, route)| {
        route.id.is_none()
            && matches!(
                executor.resolve_model_reference(&route.source),
                Ok(ResolvedModelRoute::Provider { provider_id: source, upstream_model_id: model, .. })
                    if source == provider_id && model == upstream_model_id
            )
    })
}

pub(super) struct FailedAttempt {
    pub(super) cause: Box<GatewayError>,
    pub(super) retry: Option<Instant>,
}

impl FailedAttempt {
    fn new(
        cause: GatewayError,
        quota: Option<QuotaExhaustion>,
        retry_at: Option<SystemTime>,
    ) -> Self {
        let retry = quota.map(|quota| {
            let wall_time = quota
                .resets_at
                .and_then(|secs| UNIX_EPOCH.checked_add(Duration::from_secs(secs)))
                .or(retry_at);
            let delay = wall_time.map_or(DEFAULT_QUOTA_COOLDOWN, |at| {
                at.duration_since(SystemTime::now())
                    .unwrap_or_default()
                    .min(MAX_QUOTA_COOLDOWN)
            });
            Instant::now() + delay
        });
        Self {
            cause: Box::new(cause),
            retry,
        }
    }
}

impl From<GatewayError> for FailedAttempt {
    fn from(cause: GatewayError) -> Self {
        if let GatewayError::UpstreamStatus {
            status,
            body,
            retry_at,
            ..
        } = &cause
            && matches!(status.as_u16(), 402 | 403 | 429)
        {
            let quota = match serde_json::from_str::<Value>(body) {
                Ok(value) => QuotaExhaustion::from_error(value.get("error").unwrap_or(&value)),
                Err(_) => QuotaExhaustion::explicit_message(body)
                    .then_some(QuotaExhaustion { resets_at: None }),
            };
            let retry_at = *retry_at;
            return Self::new(cause, quota, retry_at);
        }
        Self {
            cause: Box::new(cause),
            retry: None,
        }
    }
}

enum FirstEvent {
    Answer,
    Incomplete,
    Failed(FailedAttempt),
}

fn first_event(value: &Value) -> Option<FirstEvent> {
    if let Some(message) = super::cache_shape::stream_failure(value) {
        let quota = QuotaExhaustion::from_error(
            value
                .pointer("/response/error")
                .or_else(|| value.get("error"))
                .unwrap_or(value),
        );
        return Some(FirstEvent::Failed(FailedAttempt::new(
            GatewayError::Upstream(if quota.is_some() {
                "quota exhausted".to_owned()
            } else {
                message
            }),
            quota,
            None,
        )));
    }
    match value.get("type").and_then(Value::as_str) {
        Some("response.completed") => Some(FirstEvent::Answer),
        Some("response.incomplete") => Some(FirstEvent::Incomplete),
        _ if super::cache_shape::contains_output_delta(value) => Some(FirstEvent::Answer),
        _ => None,
    }
}

/// The final model is deliberately not settled before returning to the client.
/// Observe actual fallback bytes (before the synthetic switch announcement),
/// relinquishing the pending hold on failure, early EOF or cancellation.
pub(super) fn on_fallback_answer(
    stream: ResponseStream,
    primary: super::failover_quota::Primary,
    until: Instant,
) -> ResponseStream {
    let mut watch = Some((primary, SseDecoder::default()));
    stream
        .map(move |item| {
            let Ok(ref bytes) = item;
            if let Some((primary, decoder)) = &mut watch {
                // Observation must never make a large or malformed frame block delivery.
                if decoder.remaining().len().saturating_add(bytes.len()) > MAX_WITNESS_FRAME_BYTES {
                    watch = None;
                } else if let Some(event) = decoder
                    .push(bytes)
                    .into_iter()
                    .filter_map(|e| serde_json::from_str::<Value>(&e.data).ok())
                    .find_map(|value| first_event(&value))
                {
                    if matches!(event, FirstEvent::Answer) {
                        primary.finish(Some(until));
                    }
                    watch = None;
                }
            }
            item
        })
        .boxed()
}

/// Settle one attempt. The last model passes through as is; earlier models
/// must produce output (or finish) within `FIRST_OUTPUT_TIMEOUT` without an
/// error, otherwise the attempt fails so the next model is tried.
pub(super) async fn settle(
    attempt: Result<(ResponseStream, Value), GatewayError>,
    last: bool,
) -> Result<(ResponseStream, Value), FailedAttempt> {
    let (stream, body) = attempt?;
    if last {
        return Ok((stream, body));
    }
    Ok((first_output(stream).await?, body))
}

/// Wait for the first output delta, a terminal event, or a stream failure,
/// then replay the buffered bytes ahead of the rest of the stream.
async fn first_output(mut stream: ResponseStream) -> Result<ResponseStream, FailedAttempt> {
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
                match first_event(&value) {
                    Some(FirstEvent::Failed(error)) => return Err(error),
                    Some(FirstEvent::Answer | FirstEvent::Incomplete) => return Ok(()),
                    None => {}
                }
            }
        }
        Err(GatewayError::Upstream("stream ended before output".to_owned()).into())
    };
    match tokio::time::timeout(FIRST_OUTPUT_TIMEOUT, wait).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(error),
        Err(_) => {
            return Err(GatewayError::Upstream(format!(
                "no output within {}s",
                FIRST_OUTPUT_TIMEOUT.as_secs()
            ))
            .into());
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

pub(super) fn reason(error: &GatewayError) -> String {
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
