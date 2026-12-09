//! Explicit model failover. A configured `FailoverRoute` retries a request
//! against the next model when the current one fails before producing any
//! output, including errors reported inside an already started stream, or
//! when no output arrives within `FIRST_OUTPUT_TIMEOUT`. The last model gets
//! no timeout and its errors pass through. Every switch is logged and announced to the
//! client as a reasoning summary event; fallbacks never cascade.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::time::Instant;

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

const INITIAL_WINDOW: Duration = Duration::from_secs(30);
const MAX_WINDOW: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(super) struct RecentFallbacks(Mutex<BTreeMap<String, RouteHistory>>);

/// One bounded record per configured route, independent of session or provider.
#[derive(Default)]
struct RouteHistory {
    issued: u64,
    applied: u64,
    preferred: Option<(usize, Instant, Duration)>,
    probe: Option<(Weak<()>, Instant)>,
}

pub(super) struct Turn {
    serial: u64,
    observed: u64,
    pub(super) first: usize,
    window: Duration,
    // Dropping a cancelled recovery request releases its reservation without a timer task.
    _probe: Option<Arc<()>>,
}

impl RecentFallbacks {
    pub(super) fn begin(&self, entry: &str) -> Turn {
        let mut routes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let route = routes.entry(entry.to_owned()).or_default();
        route.issued = route.issued.saturating_add(1);
        let mut turn = Turn {
            serial: route.issued,
            observed: route.applied,
            first: 0,
            window: INITIAL_WINDOW,
            _probe: None,
        };
        if let Some((slot, until, span)) = route.preferred {
            let now = Instant::now();
            if now < until
                || route
                    .probe
                    .as_ref()
                    .is_some_and(|(owner, end)| owner.strong_count() != 0 && now < *end)
            {
                turn.first = slot;
            } else {
                // Only a real request probes. Fence off a stalled predecessor;
                // one still-open stream cannot keep the whole route on backup forever.
                let owner = Arc::new(());
                route.probe = Some((Arc::downgrade(&owner), now + MAX_WINDOW));
                route.applied = turn.serial;
                turn.observed = turn.serial;
                turn.window = (span * 2).min(MAX_WINDOW);
                turn._probe = Some(owner);
            }
        }
        turn
    }

    // Old completions cannot override a newer primary ACK. A failed preferred turn
    // may only withdraw the exact routing decision it actually used.
    fn update(&self, entry: &str, turn: &Turn, slot: Option<usize>, withdraw: bool) {
        let mut routes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(route) = routes.get_mut(entry) else {
            return;
        };
        if turn.serial < route.applied || withdraw && route.applied != turn.observed {
            return;
        }
        route.applied = turn.serial;
        route.probe = None;
        route.preferred = slot.map(|slot| (slot, Instant::now() + turn.window, turn.window));
    }

    pub(super) fn withdraw(&self, entry: &str, turn: &Turn) {
        self.update(entry, turn, None, true);
    }

    pub(super) fn on_completion(
        self: &Arc<Self>,
        stream: ResponseStream,
        entry: String,
        turn: Turn,
        slot: usize,
    ) -> ResponseStream {
        let watch = Watch {
            routes: Arc::clone(self),
            entry,
            turn,
            slot,
            answered: false,
        };
        let mut observe = Some((SseDecoder::default(), watch));
        let mut output = false;
        stream
            .inspect(move |item| {
                let Ok(bytes) = item.as_ref() else { return };
                let Some((decoder, _)) = observe.as_mut() else {
                    return;
                };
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
                        let completed = value
                            .pointer("/response/status")
                            .is_none_or(|s| s == "completed")
                            && value.pointer("/response/error").is_none_or(Value::is_null);
                        if let Some((_, mut watch)) = observe.take() {
                            watch.answered = completed
                                && (output
                                    || value
                                        .pointer("/response/output")
                                        .and_then(Value::as_array)
                                        .is_some_and(|items| !items.is_empty()));
                        }
                        return;
                    }
                }
            })
            .boxed()
    }
}

struct Watch {
    routes: Arc<RecentFallbacks>,
    entry: String,
    turn: Turn,
    slot: usize,
    answered: bool,
}

impl Drop for Watch {
    fn drop(&mut self) {
        if self.slot == self.turn.first && self.slot != 0 {
            // The backup cannot ACK the primary; hits never extend a window.
            if !self.answered {
                self.routes.withdraw(&self.entry, &self.turn);
            }
        } else if self.answered {
            self.routes.update(
                &self.entry,
                &self.turn,
                (self.slot != 0).then_some(self.slot),
                false,
            );
        }
    }
}

/// Request/credential errors may fall back as before but cannot steer the next request.
pub(super) fn temporary_error(error: &GatewayError) -> bool {
    match error {
        GatewayError::UpstreamStatus { status, .. } => {
            status.is_server_error() || matches!(status.as_u16(), 408 | 429)
        }
        GatewayError::Http(error) => error.is_timeout() || error.is_connect() || error.is_body(),
        // A generic stream error lost its typed cause. It still fails this request
        // over, but could be a per-input rejection and must not steer other requests.
        _ => false,
    }
}

pub(super) fn route_by_entry<'a>(
    routes: &'a [FailoverRoute],
    model: &str,
) -> Option<&'a FailoverRoute> {
    if let Some(id) = model
        .strip_prefix(crate::config::FUSION_MODEL_PREFIX)
        .or_else(|| model.strip_prefix(crate::config::LEGACY_FUSION_MODEL_PREFIX))
    {
        return routes.iter().find(|route| route.id.as_deref() == Some(id));
    }
    routes
        .iter()
        .find(|route| route.id.is_none() && route.source == model)
}

pub(super) fn route_for<'a>(
    routes: &'a [FailoverRoute],
    executor: &GatewayExecutor,
    provider_id: &str,
    upstream_model_id: &str,
    selected_entry: Option<&str>,
    requested: Option<&str>,
) -> Option<&'a FailoverRoute> {
    if routes.is_empty() {
        return None;
    }
    // Only the planner may attach an explicit failover entry. A display
    // name can also be present on an explicitly redirected title request.
    if let Some(entry) = selected_entry {
        return route_by_entry(routes, entry);
    }
    if requested.is_some_and(|model| {
        model.starts_with(crate::config::FUSION_MODEL_PREFIX)
            || model.starts_with(crate::config::LEGACY_FUSION_MODEL_PREFIX)
    }) {
        return None;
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

/// Keep configured slot identities stable for the recent-fallback tracker.
pub(super) struct Candidate<'a> {
    pub slot: usize,
    pub model: &'a String,
    pub target: ResolvedModelRoute,
}

pub(super) struct AttemptOrder<'a> {
    pub candidates: Vec<Candidate<'a>>,
    pub skipped_first: Option<(&'a String, GatewayError)>,
}

pub(super) fn attempt_order<'a>(
    executor: &GatewayExecutor,
    route: &'a FailoverRoute,
    preferred: usize,
) -> AttemptOrder<'a> {
    let mut candidates = Vec::with_capacity(route.fallbacks.len() + 1);
    let mut skipped_first = None;
    for (slot, model) in route.models().enumerate() {
        match executor.resolve_model_reference(model) {
            Ok(target) => candidates.push(Candidate {
                slot,
                model,
                target,
            }),
            Err(error) if slot == preferred => skipped_first = Some((model, error)),
            Err(_) => {}
        }
    }
    // Move only the preferred member. Every remaining *routable* member
    // retains its configured order; the last of them gets no first-token deadline.
    if let Some(index) = candidates
        .iter()
        .position(|candidate| candidate.slot == preferred)
    {
        candidates[..=index].rotate_right(1);
    }
    AttemptOrder {
        candidates,
        skipped_first,
    }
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
    route: ResolvedModelRoute,
    mut body: Value,
    primary: &RequestPlan,
    headers: &HeaderMap,
) -> Result<RequestPlan, GatewayError> {
    let downstream_model = primary
        .downstream_model
        .clone()
        .or_else(|| body.get("model").and_then(Value::as_str).map(str::to_owned));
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
