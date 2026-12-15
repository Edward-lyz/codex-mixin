use std::collections::{BTreeMap, HashMap, btree_map::Entry};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::plugin::{RedactionSession, StreamRestoreFsm, ThinkTagStripper, TurnTelemetry};
use crate::plugin_host::now_ms;
use crate::protocol::ResponseStream;
use crate::protocol::openai_events::{UpstreamAttemptMetadata, bounded_reported_model};
use crate::protocol::sse::{SseDecoder, encode_event, encode_raw_event, response_failed_payload};

use super::telemetry::{TelemetryEvent, TelemetryHub};

// Bound per-response FSM and replay accounting state. Exceeding this limit fails closed.
const MAX_STREAM_CHANNELS: usize = 1024;

pub(super) struct StreamWrapConfig {
    pub(super) provider_id: String,
    pub(super) catalog_slug: String,
    pub(super) upstream_model_id: String,
    pub(super) redaction: Option<Arc<RedactionSession>>,
    pub(super) strip_think_tags: bool,
    pub(super) guard_empty_reply: bool,
    pub(super) telemetry: Option<Arc<TelemetryHub>>,
    pub(super) turn_only: bool,
    pub(super) attempt_metadata: AttemptMetadataSource,
}

pub(super) enum AttemptMetadataSource {
    RawWire,
    Mapped(Option<UpstreamAttemptMetadata>),
}

struct StreamState {
    started_at: Instant,
    started_ms: u64,
    first_token_ms: Option<u64>,
    channels: BTreeMap<(ItemKey, Field), Channel>,
    output_text_bytes: usize,
    reasoning_bytes: usize,
    has_tool_calls: bool,
    input_tokens: Option<u64>,
    output_tokens: u64,
    cached_tokens: Option<u64>,
    reasoning_tokens: u64,
    reported_model: Option<String>,
    finish_reason: Option<String>,
    error: Option<String>,
}

impl StreamState {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            started_ms: now_ms(),
            first_token_ms: None,
            channels: BTreeMap::new(),
            output_text_bytes: 0,
            reasoning_bytes: 0,
            has_tool_calls: false,
            input_tokens: None,
            output_tokens: 0,
            cached_tokens: None,
            reasoning_tokens: 0,
            reported_model: None,
            finish_reason: None,
            error: None,
        }
    }

    fn note_first_token(&mut self) {
        if self.first_token_ms.is_none() {
            self.first_token_ms = Some(self.started_at.elapsed().as_millis() as u64);
        }
    }

    fn visible_text_bytes(&self, cfg: &StreamWrapConfig) -> usize {
        if !cfg.strip_think_tags && cfg.redaction.is_none() {
            return self.output_text_bytes;
        }
        // A complete item is an alternate projection of its deltas, not new text.
        self.channels
            .iter()
            .filter_map(|((_, field), channel)| {
                matches!(field, Field::Text(_))
                    .then_some(channel.delta_bytes.max(channel.snapshot_bytes))
            })
            .fold(0, usize::saturating_add)
    }

    fn channel(&mut self, key: ItemKey, field: Field) -> Result<&mut Channel, StreamFailure> {
        let can_insert = self.channels.len() < MAX_STREAM_CHANNELS;
        match self.channels.entry((key, field)) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) if can_insert => Ok(entry.insert(Channel::default())),
            Entry::Vacant(_) => Err(StreamFailure::ChannelLimit),
        }
    }
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
enum ItemKey {
    Index(u64),
    Id(String),
}

impl ItemKey {
    fn from_event(event: &Value) -> Self {
        event["item_id"]
            .as_str()
            .or_else(|| event.pointer("/item/id").and_then(Value::as_str))
            .map_or_else(
                || Self::Index(event["output_index"].as_u64().unwrap_or(0)),
                |id| Self::Id(id.to_owned()),
            )
    }

    fn from_item(item: &Value, index: usize) -> Self {
        item["id"]
            .as_str()
            .map_or_else(|| Self::Index(index as u64), |id| Self::Id(id.to_owned()))
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Field {
    Text(u64),
    Arguments,
    CustomInput,
}

impl Field {
    fn delta_name(self) -> &'static str {
        match self {
            Self::Text(_) => "response.output_text.delta",
            Self::Arguments => "response.function_call_arguments.delta",
            Self::CustomInput => "response.custom_tool_call_input.delta",
        }
    }

    fn value_key(self) -> &'static str {
        match self {
            Self::Text(_) => "text",
            Self::Arguments => "arguments",
            Self::CustomInput => "input",
        }
    }
}

#[derive(Default)]
struct Channel {
    restorer: StreamRestoreFsm,
    think_stripper: ThinkTagStripper,
    snapshot_counts: HashMap<String, u64>,
    identity: Option<Value>,
    delta_bytes: usize,
    snapshot_bytes: usize,
}

impl Channel {
    fn push(&mut self, delta: &str, cfg: &StreamWrapConfig, field: Field) -> String {
        let text = cfg.redaction.as_ref().map_or_else(
            || delta.to_owned(),
            |session| self.restorer.push(delta, session),
        );
        if matches!(field, Field::Text(_)) && cfg.strip_think_tags {
            self.think_stripper.push(&text)
        } else {
            text
        }
    }

    fn flush(&mut self, cfg: &StreamWrapConfig, field: Field) -> Option<Bytes> {
        let mut event = self.identity.take()?;
        let mut text = cfg
            .redaction
            .as_ref()
            .map_or_else(String::new, |session| self.restorer.finish(session));
        if matches!(field, Field::Text(_)) && cfg.strip_think_tags {
            text = self.think_stripper.push(&text);
            text.push_str(&self.think_stripper.finish());
        }
        if text.is_empty() {
            return None;
        }
        self.delta_bytes = self.delta_bytes.saturating_add(text.len());
        event["delta"] = Value::String(text);
        encode_value(field.delta_name(), &event)
    }

    fn snapshot(&mut self, value: &mut Value, cfg: &StreamWrapConfig, field: Field) {
        let Some(text) = value[field.value_key()].as_str() else {
            return;
        };
        let mut snapshot = Self::default();
        let mut restored = snapshot.push(text, cfg, field);
        if let Some(session) = &cfg.redaction {
            let tail = snapshot.restorer.finish(session);
            if matches!(field, Field::Text(_)) && cfg.strip_think_tags {
                restored.push_str(&snapshot.think_stripper.push(&tail));
            } else {
                restored.push_str(&tail);
            }
        }
        if matches!(field, Field::Text(_)) && cfg.strip_think_tags {
            restored.push_str(&snapshot.think_stripper.finish());
        }
        for (token, count) in snapshot.restorer.by_placeholder {
            let total = self.snapshot_counts.entry(token).or_default();
            *total = (*total).max(count);
        }
        self.snapshot_bytes = self.snapshot_bytes.max(restored.len());
        value[field.value_key()] = Value::String(restored);
    }
}

struct Settlement {
    cfg: StreamWrapConfig,
    state: StreamState,
    settled: bool,
}

impl Settlement {
    fn settle(&mut self, ended_as: Option<&str>) {
        if self.settled {
            return;
        }
        self.settled = true;
        if let Some(reason) = ended_as {
            self.state.finish_reason = Some(reason.to_owned());
            self.state.error = Some(reason.to_owned());
        }
        emit_summary(&self.cfg, &self.state);
    }
}

impl Drop for Settlement {
    fn drop(&mut self) {
        self.settle(Some("stream_cancelled"));
    }
}

pub(super) fn wrap_stream(mut inner: ResponseStream, cfg: StreamWrapConfig) -> ResponseStream {
    let needs_rewrite = cfg.redaction.is_some() || cfg.strip_think_tags || cfg.guard_empty_reply;
    let mut lifecycle = Settlement {
        cfg,
        state: StreamState::new(),
        settled: false,
    };
    let stream = async_stream::stream! {
        let mut decoder = SseDecoder::default();
        loop {
            let next = inner.next().await;
            let eof = next.is_none();
            let chunk = match next {
                Some(Ok(chunk)) => chunk,
                Some(Err(never)) => match never {},
                None if !lifecycle.settled && !decoder.remaining().is_empty() => {
                    // Some upstreams close after a final data line. Finish the
                    // frame in the decoder, never bypass restoration with raw bytes.
                    Bytes::from_static(b"\n\n")
                }
                None => break,
            };
            if !lifecycle.settled {
                for event in decoder.push(&chunk) {
                    if eof && serde_json::from_str::<serde::de::IgnoredAny>(&event.data).is_err() {
                        continue;
                    }
                    let (frames, terminal) = process_event(
                        event.event.as_deref(), &event.data, needs_rewrite, &lifecycle.cfg, &mut lifecycle.state,
                    );
                    if terminal {
                        lifecycle.settle(None);
                    }
                    for bytes in frames {
                        yield Ok::<Bytes, Infallible>(bytes);
                    }
                    if terminal {
                        if needs_rewrite {
                            return;
                        }
                        break;
                    }
                }
            }
            if eof {
                break;
            }
            if !needs_rewrite {
                yield Ok::<Bytes, Infallible>(chunk);
            }
        }
        lifecycle.settle(Some("stream_missing_terminal"));
    };
    stream.boxed()
}

#[derive(Clone, Copy)]
enum StreamFailure {
    ChannelLimit,
    EmptyReply,
}

fn process_event(
    event_name: Option<&str>,
    data: &str,
    rewrite: bool,
    cfg: &StreamWrapConfig,
    state: &mut StreamState,
) -> (Vec<Bytes>, bool) {
    let Ok(mut value) = serde_json::from_str::<Value>(data) else {
        return (
            if rewrite {
                vec![encode_raw_event(event_name.unwrap_or("message"), data)]
            } else {
                Vec::new()
            },
            false,
        );
    };
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .or(event_name)
        .unwrap_or("message")
        .to_owned();
    let terminal = matches!(
        kind.as_str(),
        "response.completed" | "response.incomplete" | "response.failed" | "error"
    );
    if matches!(cfg.attempt_metadata, AttemptMetadataSource::RawWire)
        && matches!(
            kind.as_str(),
            "response.created"
                | "response.in_progress"
                | "response.completed"
                | "response.incomplete"
        )
        && let Some(model) = value.pointer("/response/model").and_then(Value::as_str)
    {
        state.reported_model = bounded_reported_model(model).map(str::to_owned);
    }
    update_metrics_from_event(&kind, &value, state);
    if !rewrite {
        return (Vec::new(), terminal);
    }

    let mut frames = Vec::new();
    match rewrite_event(&kind, &mut value, cfg, state, &mut frames) {
        Ok(should_emit) => {
            if should_emit {
                frames.extend(encode_value(&kind, &value));
            }
            (frames, terminal)
        }
        Err(failure) => {
            let (code, message, error) = match failure {
                StreamFailure::ChannelLimit => (
                    "redaction_stream_limit",
                    "Upstream exceeded the response transformation channel limit",
                    "redaction_stream_limit",
                ),
                StreamFailure::EmptyReply => (
                    "empty_reply",
                    "Upstream returned reasoning without visible reply text",
                    "empty_reply_guarded",
                ),
            };
            state.error = Some(error.to_owned());
            state.finish_reason = Some("response.failed".to_owned());
            let failed = response_failed_payload(
                None,
                Some(&cfg.upstream_model_id),
                message.to_owned(),
                code,
            );
            (
                encode_value("response.failed", &failed)
                    .into_iter()
                    .collect(),
                true,
            )
        }
    }
}

fn rewrite_event(
    kind: &str,
    value: &mut Value,
    cfg: &StreamWrapConfig,
    state: &mut StreamState,
    frames: &mut Vec<Bytes>,
) -> Result<bool, StreamFailure> {
    let content_index = value["content_index"].as_u64().unwrap_or(0);
    let field = match kind {
        "response.output_text.delta"
        | "response.output_text.done"
        | "response.content_part.added"
        | "response.content_part.done" => Some(Field::Text(content_index)),
        "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
            Some(Field::Arguments)
        }
        "response.custom_tool_call_input.delta" | "response.custom_tool_call_input.done" => {
            Some(Field::CustomInput)
        }
        _ => None,
    };
    if let Some(field) = field {
        return rewrite_field(kind, value, field, cfg, state, frames);
    }
    if matches!(
        kind,
        "response.output_item.added" | "response.output_item.done"
    ) {
        let key = ItemKey::from_event(value);
        rewrite_item(
            key,
            &mut value["item"],
            kind.ends_with(".done"),
            cfg,
            state,
            frames,
        )?;
    }
    if matches!(
        kind,
        "response.completed" | "response.incomplete" | "response.failed" | "error"
    ) {
        for ((_, field), channel) in &mut state.channels {
            frames.extend(channel.flush(cfg, *field));
        }
        if let Some(items) = value
            .pointer_mut("/response/output")
            .and_then(Value::as_array_mut)
        {
            for (index, item) in items.iter_mut().enumerate() {
                rewrite_item(
                    ItemKey::from_item(item, index),
                    item,
                    false,
                    cfg,
                    state,
                    frames,
                )?;
            }
        }
    }
    if kind == "response.completed"
        && cfg.guard_empty_reply
        && state.visible_text_bytes(cfg) == 0
        && !state.has_tool_calls
        && (state.reasoning_bytes > 0 || (cfg.strip_think_tags && state.output_text_bytes > 0))
    {
        return Err(StreamFailure::EmptyReply);
    }
    Ok(true)
}

fn rewrite_field(
    kind: &str,
    value: &mut Value,
    field: Field,
    cfg: &StreamWrapConfig,
    state: &mut StreamState,
    frames: &mut Vec<Bytes>,
) -> Result<bool, StreamFailure> {
    if cfg.redaction.is_none() && !(matches!(field, Field::Text(_)) && cfg.strip_think_tags) {
        return Ok(true);
    }
    let key = ItemKey::from_event(value);
    if kind == field.delta_name() {
        let Some(delta) = value["delta"].as_str() else {
            return Ok(true);
        };
        let channel = state.channel(key, field)?;
        if channel.identity.is_none() {
            let mut identity = json!({"type": kind});
            for key in ["item_id", "output_index", "content_index"] {
                if let Some(value) = value.get(key) {
                    identity[key] = value.clone();
                }
            }
            channel.identity = Some(identity);
        }
        let text = channel.push(delta, cfg, field);
        channel.delta_bytes = channel.delta_bytes.saturating_add(text.len());
        if text.is_empty() {
            return Ok(false);
        }
        value["delta"] = Value::String(text);
        return Ok(true);
    }
    let should_flush = kind.ends_with(".done");
    let snapshot = if kind.starts_with("response.content_part.") {
        let Some(part) = value.get_mut("part") else {
            return Ok(true);
        };
        part
    } else {
        value
    };
    rewrite_snapshot(key, field, snapshot, should_flush, cfg, state, frames)?;
    Ok(true)
}

fn rewrite_item(
    key: ItemKey,
    item: &mut Value,
    should_flush: bool,
    cfg: &StreamWrapConfig,
    state: &mut StreamState,
    frames: &mut Vec<Bytes>,
) -> Result<(), StreamFailure> {
    let field = match item["type"].as_str() {
        Some("function_call") => Some(Field::Arguments),
        Some("custom_tool_call") => Some(Field::CustomInput),
        _ => None,
    };
    if let Some(field) = field {
        rewrite_snapshot(key, field, item, should_flush, cfg, state, frames)?;
    } else if let Some(content) = item.get_mut("content").and_then(Value::as_array_mut) {
        for (index, part) in content.iter_mut().enumerate() {
            rewrite_snapshot(
                key.clone(),
                Field::Text(index as u64),
                part,
                should_flush,
                cfg,
                state,
                frames,
            )?;
        }
    }
    Ok(())
}

fn rewrite_snapshot(
    key: ItemKey,
    field: Field,
    value: &mut Value,
    should_flush: bool,
    cfg: &StreamWrapConfig,
    state: &mut StreamState,
    frames: &mut Vec<Bytes>,
) -> Result<(), StreamFailure> {
    if value[field.value_key()].as_str().is_none_or(str::is_empty)
        || (cfg.redaction.is_none() && !(matches!(field, Field::Text(_)) && cfg.strip_think_tags))
    {
        return Ok(());
    }
    let channel = state.channel(key, field)?;
    if should_flush {
        frames.extend(channel.flush(cfg, field));
    }
    channel.snapshot(value, cfg, field);
    Ok(())
}

fn update_metrics_from_event(kind: &str, value: &Value, state: &mut StreamState) {
    match kind {
        "response.output_text.delta" | "response.output_text.done" => {
            let delta = value["delta"].as_str().unwrap_or_default();
            let full = value["text"].as_str().unwrap_or_default();
            if !delta.is_empty() || !full.is_empty() {
                state.note_first_token();
                state.output_text_bytes = state
                    .output_text_bytes
                    .saturating_add(delta.len())
                    .max(full.len());
            }
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if let Some(delta) = value["delta"].as_str().filter(|delta| !delta.is_empty()) {
                state.note_first_token();
                state.reasoning_bytes = state.reasoning_bytes.saturating_add(delta.len());
            }
        }
        "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
            state.note_first_token();
            state.has_tool_calls = true;
        }
        "response.output_item.added" | "response.output_item.done" => {
            state.has_tool_calls |= is_tool(&value["item"])
        }
        "response.completed" | "response.incomplete" | "response.failed" | "error" => {
            observe_terminal(kind, value, state)
        }
        _ => {}
    }
}

fn is_tool(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("function_call" | "custom_tool_call")
    )
}

fn observe_terminal(kind: &str, value: &Value, state: &mut StreamState) {
    state.finish_reason = Some(kind.to_owned());
    if matches!(kind, "response.failed" | "error") {
        // Keep the upstream message on the wire only: it can include prompt
        // fragments. Observer diagnostics use recognized, bounded categories.
        let code = value
            .pointer("/response/error/code")
            .or_else(|| value.pointer("/error/code"))
            .and_then(Value::as_str);
        state.error = Some(
            code.filter(|reason| {
                matches!(
                    *reason,
                    "rate_limit_exceeded"
                        | "invalid_request_error"
                        | "context_length_exceeded"
                        | "server_error"
                        | "insufficient_quota"
                        | "content_filter"
                        | "authentication_error"
                        | "timeout"
                )
            })
            .unwrap_or("stream_failed")
            .to_owned(),
        );
    }
    if let Some(output) = value.pointer("/response/output").and_then(Value::as_array) {
        state.has_tool_calls |= output.iter().any(is_tool);
        let text_bytes: usize = output
            .iter()
            .filter_map(|item| item["content"].as_array())
            .flatten()
            .filter(|part| part["type"] == "output_text")
            .filter_map(|part| part["text"].as_str())
            .map(str::len)
            .sum();
        state.output_text_bytes = state.output_text_bytes.max(text_bytes);
    }
    if let Some(usage) = value.pointer("/response/usage") {
        state.input_tokens = usage["input_tokens"].as_u64();
        state.output_tokens = usage["output_tokens"].as_u64().unwrap_or(0);
        state.cached_tokens = usage
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64);
        state.reasoning_tokens = usage
            .pointer("/output_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
    }
}

fn encode_value(event: &str, value: &Value) -> Option<Bytes> {
    encode_event(event, value).ok()
}

fn emit_summary(cfg: &StreamWrapConfig, state: &StreamState) {
    let Some(hub) = &cfg.telemetry else {
        return;
    };
    let mut redactions = BTreeMap::<_, (u64, u64)>::new();
    let mut restored_delta = 0u64;
    if let Some(session) = &cfg.redaction {
        redactions.extend(
            session
                .masked_by_rule
                .iter()
                .map(|(key, count)| (key.clone(), (*count, 0))),
        );
        for channel in state.channels.values() {
            // Completion snapshots and delta streams are projections of the same logical field.
            for token in channel.restorer.by_placeholder.keys().chain(
                channel
                    .snapshot_counts
                    .keys()
                    .filter(|token| !channel.restorer.by_placeholder.contains_key(*token)),
            ) {
                if let Some(rule) = session.placeholder_rule(token) {
                    let count = channel
                        .restorer
                        .by_placeholder
                        .get(token)
                        .copied()
                        .unwrap_or(0)
                        .max(channel.snapshot_counts.get(token).copied().unwrap_or(0));
                    let total = &mut redactions.entry(rule.clone()).or_default().1;
                    *total = total.saturating_add(count);
                    restored_delta = restored_delta.saturating_add(count);
                }
            }
        }
    }
    let metadata = match &cfg.attempt_metadata {
        AttemptMetadataSource::Mapped(metadata) => {
            metadata.as_ref().map(UpstreamAttemptMetadata::snapshot)
        }
        AttemptMetadataSource::RawWire => None,
    };
    let (input_usage_present, cached_usage_present) = metadata
        .as_ref()
        .and_then(|metadata| metadata.usage)
        .unwrap_or_else(|| (state.input_tokens.is_some(), state.cached_tokens.is_some()));
    let output_text_bytes = state.visible_text_bytes(cfg);
    let turn = TurnTelemetry {
        timestamp_ms: now_ms(),
        provider_id: cfg.provider_id.clone(),
        catalog_slug: cfg.catalog_slug.clone(),
        upstream_model_id: cfg.upstream_model_id.clone(),
        reported_model: metadata.map_or_else(
            || state.reported_model.clone(),
            |metadata| metadata.reported_model,
        ),
        ttft_ms: state.first_token_ms,
        total_ms: state.started_at.elapsed().as_millis() as u64,
        input_tokens: state.input_tokens.unwrap_or(0),
        output_tokens: state.output_tokens,
        cached_tokens: state.cached_tokens.unwrap_or(0),
        reasoning_tokens: state.reasoning_tokens,
        output_text_bytes,
        reasoning_bytes: state.reasoning_bytes,
        empty_reply: (state.error.is_none()
            || state.error.as_deref() == Some("empty_reply_guarded"))
            && output_text_bytes == 0
            && !state.has_tool_calls,
        http_status: Some(200),
        finish_reason: state.finish_reason.clone(),
        error: state.error.clone(),
    };
    hub.emit(TelemetryEvent {
        subscription_only: false,
        turn,
        masked_delta: cfg
            .redaction
            .as_ref()
            .map_or(0, |session| session.masked_count as u64),
        restored_delta,
        redactions,
        usage_present: input_usage_present && cached_usage_present,
        input_usage_present,
        cached_usage_present,
        turn_only: cfg.turn_only,
        started_ms: state.started_ms,
    });
}
