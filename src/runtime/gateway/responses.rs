use std::collections::BTreeMap;

use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::Value;

use crate::error::{ErrorReason, GatewayError};
use crate::protocol::openai_events::UpstreamAttemptMetadata;
use crate::protocol::sse::{
    SseDecoder, encode_raw_event, event_contains_response_metadata, public_stream_message,
    response_failed_payload,
};

use crate::protocol::{CollectedResponse, ResponseStream};
use crate::upstream::CustomResponsesTimeout;

pub(super) const MISSING_TERMINAL_RESPONSE: &str =
    "upstream stream ended before a terminal response";

pub(crate) fn map_openai_responses_sse<S>(
    upstream: S,
    upstream_model: String,
    downstream_model: String,
    plaintext_collaboration: bool,
) -> ResponseStream
where
    S: futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    map_responses_with_timeout(
        upstream,
        upstream_model,
        downstream_model,
        plaintext_collaboration,
        None,
        None,
        None,
    )
}

pub(super) fn map_responses_with_timeout<S>(
    upstream: S,
    upstream_model: String,
    downstream_model: String,
    plaintext_collaboration: bool,
    custom_timeout: Option<CustomResponsesTimeout>,
    attempt_metadata: Option<UpstreamAttemptMetadata>,
    observation: Option<super::PrefixObservation>,
) -> ResponseStream
where
    S: futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    let virtual_route = super::router::virtual_route_id(&downstream_model).is_some();
    async_stream::stream! {
        let mut decoder = SseDecoder::default();
        let mut observer = observation.map(super::UpstreamCacheObserver::new);
        let mut response_id = None;
        let mut failure = None;
        let mut failure_reason = ErrorReason::ProviderUnavailable;
        tokio::pin!(upstream);
        'read: while let Some(chunk) = upstream.next().await {
            match chunk {
                Ok(bytes) => {
                    for event in decoder.push(&bytes) {
                        let event_name = event.event.as_deref().unwrap_or("message");
                        if event_name == crate::provider::remote::ROUTE_EVENT {
                            // The mapper owns observation for bounded Responses
                            // streams. Other streams already observed this hop.
                            if let Some(report) = observer.as_mut() {
                                report.observe_route(&event.data);
                            }
                            continue;
                        }
                        if event.data == "[DONE]" {
                            if custom_timeout.is_some() {
                                break 'read;
                            }
                            yield Ok(encode_raw_event(event_name, &event.data));
                            continue;
                        }
                        // Image and other large items need no JSON allocation.
                        // Escaped namespace strings still take the rewrite path.
                        let collaboration_item = plaintext_collaboration && matches!(event_name, "response.output_item.added" | "response.output_item.done" | "message")
                            && (event.data.contains("codex_mixin_collaboration") || event.data.contains("\\u"));
                        // Some providers send only data: lines. Do not parse every
                        // delta (or image) just to find a possible terminal event.
                        let terminal_candidate = custom_timeout.is_some() && (event_name == "error"
                            || (event_name == "message"
                                && (["response.completed", "response.incomplete", "response.failed", "\"error\""]
                                    .iter().any(|name| event.data.contains(name))
                                    || escaped_terminal_event(event.data.as_bytes()))));
                        let route_metadata = virtual_route && event_name == "message"
                            && (event.data.contains("\"response\"") || event.data.contains("\\u"));
                        if !event_contains_response_metadata(event_name) && !collaboration_item && !terminal_candidate && !route_metadata
                        {
                            let needs_metadata = (attempt_metadata.is_some() || (custom_timeout.is_some() && response_id.is_none()))
                                && event_name == "message"
                                && (event.data.contains("\"response\"") || event.data.contains("\\u"));
                            if (needs_metadata || observer.as_ref().is_some_and(|report| report.needs_event(event.data.as_bytes())))
                                && let Ok(payload) = serde_json::from_str::<Value>(&event.data)
                            {
                                if let Some(report) = observer.as_mut() {
                                    report.observe_value(&payload);
                                }
                                note_response_metadata(attempt_metadata.as_ref(), &mut response_id, &payload, event_name);
                            }
                            yield Ok(encode_raw_event(event_name, &event.data));
                            continue;
                        }
                        match serde_json::from_str::<Value>(&event.data) {
                            Ok(mut payload) => {
                                if custom_timeout.is_some() {
                                    accept_custom_event(observer.as_mut(), &mut payload, event_name);
                                }
                                note_response_metadata(attempt_metadata.as_ref(), &mut response_id, &payload, event_name);
                                if plaintext_collaboration
                                    && let Err(error) = crate::protocol::convert::collaboration::restore_event(&mut payload)
                                {
                                    yield Ok(collaboration_failure(&error, &downstream_model));
                                    return;
                                }
                                rewrite_response_model_field(
                                    &mut payload,
                                    event_name,
                                    &upstream_model,
                                    &downstream_model,
                                    virtual_route,
                                );
                                yield Ok(encode_raw_event(event_name, &payload.to_string()));
                                // A provider may leave the socket open after a terminal
                                // frame. Never turn a completed turn into a late timeout.
                                if custom_timeout.is_some() && terminal_event(&payload, event_name) {
                                    return;
                                }
                            }
                            Err(_) => {
                                for (recovered_name, recovered_data) in
                                    split_malformed_metadata_events(event_name, &event.data)
                                {
                                    match serde_json::from_str::<Value>(&recovered_data) {
                                        Ok(mut payload) => {
                                            if custom_timeout.is_some() {
                                                accept_custom_event(observer.as_mut(), &mut payload, &recovered_name);
                                            }
                                            note_response_metadata(attempt_metadata.as_ref(), &mut response_id, &payload, &recovered_name);
                                            if plaintext_collaboration
                                                && let Err(error) = crate::protocol::convert::collaboration::restore_event(&mut payload)
                                            {
                                                yield Ok(collaboration_failure(&error, &downstream_model));
                                                return;
                                            }
                                            rewrite_response_model_field(
                                                &mut payload,
                                                &recovered_name,
                                                &upstream_model,
                                                &downstream_model,
                                                virtual_route,
                                            );
                                            yield Ok(encode_raw_event(&recovered_name, &payload.to_string()));
                                            if custom_timeout.is_some() && terminal_event(&payload, &recovered_name) {
                                                return;
                                            }
                                        }
                                        Err(_) => {
                                            yield Ok(encode_raw_event(
                                                &recovered_name,
                                                &recovered_data,
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    let message = if let Some(timeout) = custom_timeout {
                        let (timeout_kind, budget, timeout_message) = match timeout {
                            CustomResponsesTimeout::ReadIdle(budget) => ("read_idle", budget, "upstream stream timed out"),
                            CustomResponsesTimeout::Total(budget) => ("total", budget, "upstream request timed out"),
                        };
                        let error = error.without_url();
                        tracing::warn!(
                            phase = "response_body",
                            is_timeout = error.is_timeout(),
                            timeout_kind,
                            timeout_ms = budget.as_millis(),
                            error = %crate::error::format_error_chain(&error),
                            "upstream Responses stream failed"
                        );
                        if error.is_timeout() {
                            failure_reason = ErrorReason::Timeout;
                            timeout_message.to_owned()
                        } else {
                            "upstream stream interrupted".to_owned()
                        }
                    } else {
                        error.to_string()
                    };
                    failure = Some(message);
                    break;
                }
            }
        }
        // Custom Responses streams return at a terminal event. EOF or a Chat
        // sentinel before that point must not leave the client waiting for one.
        if custom_timeout.is_some() || failure.is_some() {
            let message = failure.unwrap_or_else(|| MISSING_TERMINAL_RESPONSE.to_owned());
            if let Some(report) = observer.as_mut() {
                report.record_stream_failure(&message);
            }
            // Only custom streams stop at their terminal frame. A later
            // official transport error must not fail an already completed ID.
            let response_id = custom_timeout.and(response_id);
            let message = failure_reason.describe(&message);
            let payload = response_failed_payload(response_id, Some(&downstream_model), message, "server_error");
            yield Ok(encode_raw_event("response.failed", &payload.to_string()));
        } else if !decoder.remaining().is_empty() {
            yield Ok(Bytes::copy_from_slice(decoder.remaining()));
        }
    }
    .boxed()
}

fn accept_custom_event(
    observer: Option<&mut super::UpstreamCacheObserver>,
    payload: &mut Value,
    event_name: &str,
) {
    // A named event can omit the JSON discriminator. Give the first-output
    // guard, accounting and downstream adapters the same terminal identity.
    if is_terminal(event_name) && payload.is_object() && !payload["type"].is_string() {
        payload["type"] = Value::String(event_name.to_owned());
    }
    if let Some(observer) = observer {
        observer.observe_value(payload);
    }
}

fn note_response_metadata(
    metadata: Option<&UpstreamAttemptMetadata>,
    response_id: &mut Option<String>,
    payload: &Value,
    event_name: &str,
) {
    if !event_contains_response_metadata(payload["type"].as_str().unwrap_or(event_name)) {
        return;
    }
    if response_id.is_none() {
        *response_id = payload
            .pointer("/response/id")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if let Some(metadata) = metadata {
        metadata.note_model(payload.pointer("/response/model").and_then(Value::as_str));
    }
}

fn terminal_event(payload: &Value, event_name: &str) -> bool {
    is_terminal(
        payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(event_name),
    )
}

// Escaped JSON keys and values can hide a terminal type from byte scans.
// Deserialize only the discriminator, never a second tree of deltas or images.
pub(super) fn escaped_terminal_event(data: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct EventType<'a> {
        #[serde(borrow, rename = "type")]
        name: std::borrow::Cow<'a, str>,
    }
    memchr::memmem::find(data, br"\u").is_some()
        && serde_json::from_slice::<EventType<'_>>(data).is_ok_and(|event| is_terminal(&event.name))
}

pub(super) fn is_terminal(name: &str) -> bool {
    matches!(
        name,
        "response.completed" | "response.incomplete" | "response.failed" | "error"
    )
}

pub(super) fn restore_client_search(
    mut input: ResponseStream,
    mut bridge: crate::protocol::convert::client_search::ResponsesSearch,
    model: String,
) -> ResponseStream {
    async_stream::stream!{
        let mut decoder=SseDecoder::default();
        while let Some(chunk)=input.next().await {
            let bytes=match chunk {Ok(bytes)=>bytes,Err(never)=>match never{}};
            for event in decoder.push(&bytes) {
                let name=event.event.as_deref().unwrap_or("message");
                if name=="response.failed" {yield Ok(encode_raw_event(name,&event.data));return;}
                if !matches!(name,"response.output_item.added"|"response.output_item.done"|"response.function_call_arguments.delta"|"response.function_call_arguments.done"|"response.created"|"response.in_progress"|"response.completed"|"response.incomplete"|"message") || event.data=="[DONE]" {
                    yield Ok(encode_raw_event(name,&event.data));continue;
                }
                let result=serde_json::from_str::<Value>(&event.data).map_err(|e|e.to_string()).and_then(|mut payload|
                    bridge.restore(&mut payload).map(|keep|keep.then_some(payload)));
                match result {
                    Ok(Some(value))=>{
                        let terminal=matches!(value["type"].as_str(),Some("response.completed"|"response.failed"|"response.incomplete"));
                        yield Ok(encode_raw_event(name,&value.to_string()));
                        if terminal {return;}
                    },
                    Ok(None)=>{},
                    Err(reason)=>{yield Ok(encode_raw_event("response.failed",&response_failed_payload(None,Some(&model),reason,"server_error").to_string()));return;}
                }
            }
        }
        if !decoder.remaining().is_empty() || bridge.unfinished() {
            yield Ok(encode_raw_event("response.failed",&response_failed_payload(None,Some(&model),"upstream ended during client tool discovery".to_string(),"server_error").to_string()));
        }
    }.boxed()
}

fn collaboration_failure(error: &GatewayError, model: &str) -> Bytes {
    tracing::error!(error = %crate::error::format_error_chain(error), "invalid provider collaboration response");
    encode_raw_event(
        "response.failed",
        &response_failed_payload(None, Some(model), error.to_string(), "server_error").to_string(),
    )
}

fn split_malformed_metadata_events(event_name: &str, data: &str) -> Vec<(String, String)> {
    let mut events = Vec::new();
    let mut remaining = data;
    let mut current_event = event_name.to_owned();
    loop {
        if serde_json::from_str::<Value>(remaining).is_ok() {
            events.push((current_event, remaining.to_owned()));
            return events;
        }
        let Some(marker) = remaining.find("event: ") else {
            events.push((current_event, remaining.to_owned()));
            return events;
        };
        let (prefix, suffix) = remaining.split_at(marker);
        if serde_json::from_str::<Value>(prefix).is_err() {
            events.push((current_event, remaining.to_owned()));
            return events;
        }
        let after_marker = &suffix["event: ".len()..];
        let Some(newline) = after_marker.find('\n') else {
            events.push((current_event, remaining.to_owned()));
            return events;
        };
        events.push((current_event, prefix.to_owned()));
        current_event = after_marker[..newline].trim().to_owned();
        let mut next = &after_marker[newline + 1..];
        if let Some(stripped) = next.strip_prefix("data:") {
            next = stripped.trim_start();
        }
        remaining = next;
    }
}

fn rewrite_response_model_field(
    payload: &mut Value,
    event_name: &str,
    upstream_model: &str,
    downstream_model: &str,
    virtual_route: bool,
) {
    // Providers may report a snapshot instead of the requested model. A
    // virtual route owns its public identity; direct requests keep snapshots.
    let route_metadata = virtual_route
        && event_contains_response_metadata(payload["type"].as_str().unwrap_or(event_name));
    if let Some(response) = payload
        .get_mut("response")
        .filter(|value| value.is_object())
        && (route_metadata || response["model"].as_str() == Some(upstream_model))
    {
        response["model"] = Value::String(downstream_model.to_owned());
    }
}

// Some Responses streams deliver the real output only in output_item.done.
// Keep one round's items, not the event stream or its argument deltas.
#[derive(Default)]
pub(crate) struct StreamedResponseOutput {
    items: BTreeMap<u64, Value>,
    bytes: usize,
}

impl StreamedResponseOutput {
    const MAX_BYTES: usize = 64 * 1024 * 1024;
    const MAX_ITEMS: usize = 16_384;

    pub(crate) fn observe(&mut self, payload: &Value, event_bytes: usize) {
        let Some(item) = payload.get("item").filter(|item| item.is_object()) else {
            return;
        };
        self.bytes = self.bytes.saturating_add(event_bytes);
        if self.bytes > Self::MAX_BYTES || self.items.len() == Self::MAX_ITEMS {
            // A full terminal output is still usable. If it is empty, fail
            // instead of accepting partial history and replaying orphan results.
            self.bytes = usize::MAX;
            self.items.clear();
            return;
        }
        let index = payload["output_index"].as_u64().unwrap_or_else(|| {
            self.items
                .last_key_value()
                .map_or(0, |(index, _)| index.saturating_add(1))
        });
        self.items.insert(index, item.clone());
    }

    pub(crate) fn fill(self, response: &mut Value) -> Result<(), GatewayError> {
        if response
            .get("output")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
        {
            return Ok(());
        }
        if self.bytes == usize::MAX {
            return Err(GatewayError::Upstream(
                "streamed Responses output exceeds the replay limit".to_owned(),
            ));
        }
        if let Some(response) = response.as_object_mut()
            && !self.items.is_empty()
        {
            response.insert(
                "output".to_owned(),
                Value::Array(self.items.into_values().collect()),
            );
        }
        Ok(())
    }
}

pub(crate) async fn collect_response_stream(
    stream: ResponseStream,
) -> Result<CollectedResponse, GatewayError> {
    // Other adapters and Fusion can represent only token-limit truncation.
    let response = collect_terminal_response(stream, false).await?;
    Ok(CollectedResponse { response })
}

pub(crate) async fn collect_responses_json(stream: ResponseStream) -> Result<Value, GatewayError> {
    collect_terminal_response(stream, true).await
}

async fn collect_terminal_response(
    mut stream: ResponseStream,
    preserve_incomplete: bool,
) -> Result<Value, GatewayError> {
    let mut decoder = SseDecoder::default();
    let mut completed = None;
    let mut terminal_error = None;
    let mut observed_output = StreamedResponseOutput::default();
    while let Some(chunk) = stream.next().await {
        let bytes = match chunk {
            Ok(bytes) => bytes,
            Err(never) => match never {},
        };
        for event in decoder.push(&bytes) {
            if event.data == "[DONE]" {
                continue;
            }
            let event_name = event.event.as_deref();
            let generic_event = matches!(event_name, None | Some("message"));
            if !generic_event
                && !matches!(
                    event_name,
                    Some(
                        "response.completed"
                            | "response.output_item.done"
                            | "response.incomplete"
                            | "response.failed"
                            | "error"
                    )
                )
            {
                continue;
            }
            let mut payload: Value = match serde_json::from_str(&event.data) {
                Ok(payload) => payload,
                Err(_) if generic_event => continue,
                Err(_) => {
                    return Err(GatewayError::Upstream(
                        "invalid upstream response event".to_owned(),
                    ));
                }
            };
            let kind = payload
                .get("type")
                .and_then(Value::as_str)
                .or(event_name)
                .unwrap_or_default();
            match kind {
                "response.output_item.done" => {
                    observed_output.observe(&payload, event.data.len());
                }
                "response.completed" | "response.incomplete"
                    if payload["error"].is_null()
                        && collectable_document(
                            kind,
                            &payload["response"],
                            preserve_incomplete,
                        ) =>
                {
                    completed = payload.get_mut("response").map(Value::take);
                }
                "response.completed" | "response.incomplete" | "response.failed" | "error" => {
                    terminal_error = Some(
                        payload
                            .pointer("/error/message")
                            .or_else(|| payload.pointer("/response/error/message"))
                            .or_else(|| payload.get("message"))
                            .and_then(Value::as_str)
                            .map(public_stream_message)
                            .unwrap_or("upstream response did not complete")
                            .to_owned(),
                    );
                }
                _ => {}
            }
        }
    }
    if let Some(message) = terminal_error {
        return Err(GatewayError::Other(
            crate::error::UpstreamReported(message).into(),
        ));
    }
    let mut response = completed.ok_or_else(|| {
        GatewayError::Upstream("upstream ended without response.completed".to_owned())
    })?;
    if !response.is_object() {
        return Err(GatewayError::Upstream(
            "invalid upstream response object".to_owned(),
        ));
    }
    observed_output.fill(&mut response)?;
    Ok(response)
}

fn collectable_document(kind: &str, response: &Value, preserve_incomplete: bool) -> bool {
    if !response["error"].is_null() || response["status"] == "failed" {
        return false;
    }
    // Some providers use a completed event even for a filtered document.
    // Adapters must never promote its partial answer to a normal completion.
    let reason = &response["incomplete_details"]["reason"];
    if kind == "response.incomplete"
        || response["status"] == "incomplete"
        || reason == "content_filter"
    {
        return reason == "max_output_tokens"
            || (preserve_incomplete && response["status"] == "incomplete");
    }
    true
}

#[cfg(test)]
#[path = "../../../tests/collaboration_transport/responses.rs"]
mod tests;
