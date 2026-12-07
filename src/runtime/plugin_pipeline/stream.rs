use std::convert::Infallible;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::plugin::{RedactionSession, StreamRestoreFsm, ThinkTagStripper, TurnTelemetry};
use crate::plugin_host::now_ms;
use crate::protocol::ResponseStream;
use crate::protocol::sse::{SseDecoder, encode_event, encode_raw_event, response_failed_payload};

use super::telemetry::{TelemetryEvent, TelemetryHub};

pub(super) struct StreamWrapConfig {
    pub(super) provider_id: String,
    pub(super) catalog_slug: String,
    pub(super) upstream_model_id: String,
    pub(super) redaction: Option<Arc<RedactionSession>>,
    pub(super) strip_think_tags: bool,
    pub(super) guard_empty_reply: bool,
    pub(super) telemetry: Option<Arc<TelemetryHub>>,
}

struct StreamState {
    started_at: Instant,
    first_token_ms: Option<u64>,
    text_restorer: StreamRestoreFsm,
    args_restorer: StreamRestoreFsm,
    think_stripper: ThinkTagStripper,
    output_text_bytes: usize,
    reasoning_bytes: usize,
    tool_calls: usize,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    reasoning_tokens: u64,
    reported_model: Option<String>,
    finish_reason: Option<String>,
    error: Option<String>,
    last_item_id: Option<String>,
    last_output_index: u64,
    last_content_index: u64,
}

impl StreamState {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            first_token_ms: None,
            text_restorer: StreamRestoreFsm::default(),
            args_restorer: StreamRestoreFsm::default(),
            think_stripper: ThinkTagStripper::default(),
            output_text_bytes: 0,
            reasoning_bytes: 0,
            tool_calls: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            reasoning_tokens: 0,
            reported_model: None,
            finish_reason: None,
            error: None,
            last_item_id: None,
            last_output_index: 0,
            last_content_index: 0,
        }
    }

    fn note_first_token(&mut self) {
        if self.first_token_ms.is_none() {
            self.first_token_ms = Some(self.started_at.elapsed().as_millis() as u64);
        }
    }
}

pub(super) fn wrap_stream(mut inner: ResponseStream, cfg: StreamWrapConfig) -> ResponseStream {
    let needs_rewrite = cfg.redaction.is_some() || cfg.strip_think_tags || cfg.guard_empty_reply;
    let stream = async_stream::stream! {
        let mut decoder = SseDecoder::default();
        let mut state = StreamState::new();
        while let Some(item) = inner.next().await {
            let chunk = match item {
                Ok(chunk) => chunk,
                Err(never) => match never {},
            };
            let events = decoder.push(&chunk);
            if !needs_rewrite {
                for event in &events {
                    observe_event_only(&event.data, &mut state);
                }
                yield Ok::<Bytes, Infallible>(chunk);
                continue;
            }
            for event in events {
                let emitted = process_event(
                    event.event.as_deref(),
                    &event.data,
                    &cfg,
                    &mut state,
                );
                for bytes in emitted {
                    yield Ok::<Bytes, Infallible>(bytes);
                }
            }
        }
        if !decoder.remaining().is_empty() {
            yield Ok::<Bytes, Infallible>(Bytes::copy_from_slice(decoder.remaining()));
        }
        emit_summary(&cfg, &state);
    };
    stream.boxed()
}

fn observe_event_only(data: &str, state: &mut StreamState) {
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return;
    };
    update_metrics_from_event(&value, state);
}

fn process_event(
    event_name: Option<&str>,
    data: &str,
    cfg: &StreamWrapConfig,
    state: &mut StreamState,
) -> Vec<Bytes> {
    let Ok(mut value) = serde_json::from_str::<Value>(data) else {
        return vec![encode_raw_event(event_name.unwrap_or("message"), data)];
    };
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .or(event_name)
        .unwrap_or("message")
        .to_owned();
    update_metrics_from_event(&value, state);

    match kind.as_str() {
        "response.output_text.delta" => handle_text_delta(&mut value, cfg, state),
        "response.function_call_arguments.delta" => handle_args_delta(&mut value, cfg, state),
        "response.output_text.done" => handle_text_done(&mut value, cfg, state),
        "response.completed" => handle_completed(&mut value, cfg, state),
        _ => encode_value(&kind, &value).into_iter().collect(),
    }
}

fn handle_text_delta(
    value: &mut Value,
    cfg: &StreamWrapConfig,
    state: &mut StreamState,
) -> Vec<Bytes> {
    if let Some(id) = value.get("item_id").and_then(Value::as_str) {
        state.last_item_id = Some(id.to_owned());
    }
    state.last_output_index = value
        .get("output_index")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    state.last_content_index = value
        .get("content_index")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let Some(delta) = value.get("delta").and_then(Value::as_str) else {
        return encode_value("response.output_text.delta", value)
            .into_iter()
            .collect();
    };
    let mut text = if let Some(session) = &cfg.redaction {
        state.text_restorer.push(delta, session)
    } else {
        delta.to_owned()
    };
    if cfg.strip_think_tags {
        text = state.think_stripper.push(&text);
    }
    if text.is_empty() {
        return Vec::new();
    }
    value["delta"] = Value::String(text);
    encode_value("response.output_text.delta", value)
        .into_iter()
        .collect()
}

fn handle_args_delta(
    value: &mut Value,
    cfg: &StreamWrapConfig,
    state: &mut StreamState,
) -> Vec<Bytes> {
    let Some(session) = &cfg.redaction else {
        return encode_value("response.function_call_arguments.delta", value)
            .into_iter()
            .collect();
    };
    let Some(delta) = value.get("delta").and_then(Value::as_str) else {
        return encode_value("response.function_call_arguments.delta", value)
            .into_iter()
            .collect();
    };
    let restored = state.args_restorer.push(delta, session);
    if restored.is_empty() {
        return Vec::new();
    }
    value["delta"] = Value::String(restored);
    encode_value("response.function_call_arguments.delta", value)
        .into_iter()
        .collect()
}

fn handle_text_done(
    value: &mut Value,
    cfg: &StreamWrapConfig,
    state: &mut StreamState,
) -> Vec<Bytes> {
    let mut out = Vec::new();
    let mut tail = if let Some(session) = &cfg.redaction {
        state.text_restorer.finish(session)
    } else {
        String::new()
    };
    if cfg.strip_think_tags {
        if !tail.is_empty() {
            tail = state.think_stripper.push(&tail);
        }
        tail.push_str(&state.think_stripper.finish());
    }
    if !tail.is_empty() {
        let delta_event = json!({
            "type": "response.output_text.delta",
            "item_id": state.last_item_id.as_deref().unwrap_or("msg_0"),
            "output_index": state.last_output_index,
            "content_index": state.last_content_index,
            "delta": tail,
        });
        if let Some(bytes) = encode_value("response.output_text.delta", &delta_event) {
            out.push(bytes);
        }
    }
    if let Some(done_text) = value.get("text").and_then(Value::as_str) {
        let mut transformed = if let Some(session) = &cfg.redaction {
            let mut fsm = StreamRestoreFsm::default();
            let mut restored = fsm.push(done_text, session);
            restored.push_str(&fsm.finish(session));
            restored
        } else {
            done_text.to_owned()
        };
        if cfg.strip_think_tags {
            let mut stripper = ThinkTagStripper::default();
            let mut stripped = stripper.push(&transformed);
            stripped.push_str(&stripper.finish());
            transformed = stripped;
        }
        value["text"] = Value::String(transformed);
    }
    if let Some(bytes) = encode_value("response.output_text.done", value) {
        out.push(bytes);
    }
    out
}

fn handle_completed(
    value: &mut Value,
    cfg: &StreamWrapConfig,
    state: &mut StreamState,
) -> Vec<Bytes> {
    if cfg.guard_empty_reply
        && state.output_text_bytes == 0
        && state.tool_calls == 0
        && state.reasoning_bytes > 0
    {
        state.error = Some("empty_reply_guarded".to_owned());
        let failed = response_failed_payload(
            None,
            Some(&cfg.upstream_model_id),
            "Upstream returned reasoning without visible reply text".to_owned(),
            "empty_reply",
        );
        return encode_value("response.failed", &failed)
            .into_iter()
            .collect();
    }
    if let Some(session) = &cfg.redaction
        && let Some(output) = value
            .pointer_mut("/response/output")
            .and_then(Value::as_array_mut)
    {
        for item in output {
            restore_completed_item(item, session);
        }
    }
    encode_value("response.completed", value)
        .into_iter()
        .collect()
}

fn restore_completed_item(item: &mut Value, session: &RedactionSession) {
    if let Some(content) = item.get_mut("content").and_then(Value::as_array_mut) {
        for part in content {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                let mut fsm = StreamRestoreFsm::default();
                let mut restored = fsm.push(text, session);
                restored.push_str(&fsm.finish(session));
                part["text"] = Value::String(restored);
            }
        }
    }
    if let Some(args) = item.get("arguments").and_then(Value::as_str) {
        let mut fsm = StreamRestoreFsm::default();
        let mut restored = fsm.push(args, session);
        restored.push_str(&fsm.finish(session));
        item["arguments"] = Value::String(restored);
    }
}

fn update_metrics_from_event(value: &Value, state: &mut StreamState) {
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "response.output_text.delta" => {
            if let Some(delta) = value.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                state.note_first_token();
                state.output_text_bytes = state.output_text_bytes.saturating_add(delta.len());
            }
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if let Some(delta) = value.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                state.note_first_token();
                state.reasoning_bytes = state.reasoning_bytes.saturating_add(delta.len());
            }
        }
        "response.function_call_arguments.delta" => {
            state.note_first_token();
            state.tool_calls = state.tool_calls.saturating_add(1);
        }
        "response.output_item.added" => {
            if value.pointer("/item/type").and_then(Value::as_str) == Some("function_call") {
                state.tool_calls = state.tool_calls.saturating_add(1);
            }
        }
        "response.completed" | "response.incomplete" => {
            if let Some(model) = value.pointer("/response/model").and_then(Value::as_str) {
                state.reported_model = Some(model.to_owned());
            }
            state.finish_reason = Some(kind.to_owned());
            if let Some(usage) = value.pointer("/response/usage") {
                state.input_tokens = usage
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                state.output_tokens = usage
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                state.cached_tokens = usage
                    .pointer("/input_tokens_details/cached_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                state.reasoning_tokens = usage
                    .pointer("/output_tokens_details/reasoning_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
            }
        }
        "response.failed" | "error" => {
            let msg = value
                .pointer("/response/error/message")
                .or_else(|| value.pointer("/error/message"))
                .and_then(Value::as_str)
                .unwrap_or("stream_failed");
            state.error = Some(msg.to_owned());
        }
        _ => {}
    }
}

fn encode_value(event: &str, value: &Value) -> Option<Bytes> {
    encode_event(event, value).ok()
}

fn emit_summary(cfg: &StreamWrapConfig, state: &StreamState) {
    let Some(hub) = &cfg.telemetry else {
        return;
    };
    let masked_delta = cfg
        .redaction
        .as_ref()
        .map_or(0, |session| session.masked_count as u64);
    let restored_delta =
        (state.text_restorer.restored_count + state.args_restorer.restored_count) as u64;
    let empty_reply =
        state.error.is_none() && state.output_text_bytes == 0 && state.tool_calls == 0;
    let turn = TurnTelemetry {
        timestamp_ms: now_ms(),
        provider_id: cfg.provider_id.clone(),
        catalog_slug: cfg.catalog_slug.clone(),
        upstream_model_id: cfg.upstream_model_id.clone(),
        reported_model: state.reported_model.clone(),
        ttft_ms: state.first_token_ms,
        total_ms: state.started_at.elapsed().as_millis() as u64,
        input_tokens: state.input_tokens,
        output_tokens: state.output_tokens,
        cached_tokens: state.cached_tokens,
        reasoning_tokens: state.reasoning_tokens,
        output_text_bytes: state.output_text_bytes,
        reasoning_bytes: state.reasoning_bytes,
        empty_reply,
        http_status: Some(200),
        finish_reason: state.finish_reason.clone(),
        error: state.error.clone(),
    };
    hub.emit(TelemetryEvent {
        turn,
        masked_delta,
        restored_delta,
    });
}
