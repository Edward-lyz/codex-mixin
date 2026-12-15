use std::collections::{HashMap, HashSet};
use std::convert::Infallible;

use async_stream::stream;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::images::ImageRouteRegistry;
use crate::protocol::convert::ToolNameMap;
use crate::protocol::sse::{SseDecoder, encode_event, encode_raw_event};

mod anthropic;
mod chat_reasoning;
mod chat_tools;
mod gemini;
mod openai_chat;
mod state;

pub use anthropic::map_anthropic_sse;
pub(crate) use anthropic::map_anthropic_sse_with_image_routes;
pub use gemini::map_gemini_sse;
pub(crate) use gemini::map_gemini_sse_with_image_routes;
pub(crate) use openai_chat::{map_openai_chat_sse, map_openai_chat_sse_with_usage};

// Model identifiers are telemetry labels, not arbitrary server-supplied payloads.
const MAX_REPORTED_MODEL_BYTES: usize = 256;

#[derive(Clone, Debug, Default)]
pub(crate) struct UpstreamAttemptSnapshot {
    pub(crate) reported_model: Option<String>,
    pub(crate) usage: Option<(bool, bool)>,
}

/// Internal metadata kept separate from the compatibility wire payload.
#[derive(Clone, Debug, Default)]
pub(crate) struct UpstreamAttemptMetadata(
    std::sync::Arc<std::sync::Mutex<UpstreamAttemptSnapshot>>,
);

impl UpstreamAttemptMetadata {
    pub(crate) fn snapshot(&self) -> UpstreamAttemptSnapshot {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn note_model(&self, model: Option<&str>) {
        let Some(model) = model else {
            return;
        };
        let mut metadata = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let model = bounded_reported_model(model);
        if metadata.reported_model.as_deref() != model {
            metadata.reported_model = model.map(str::to_owned);
        }
    }

    pub(super) fn note_usage(&self, input_present: bool, cached_present: bool) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .usage = Some((input_present, cached_present));
    }
}

pub(crate) fn bounded_reported_model(model: &str) -> Option<&str> {
    (!model.is_empty()
        && model.len() <= MAX_REPORTED_MODEL_BYTES
        && !model.chars().any(char::is_control))
    .then_some(model)
}

fn chat_event(kind: &str, value: Value) -> Bytes {
    encode_raw_event(kind, &value.to_string())
}

pub(super) fn coalesce_events(events: &mut Vec<Bytes>) -> Option<Bytes> {
    if events.is_empty() {
        return None;
    }
    let capacity = events.iter().map(Bytes::len).sum::<usize>();
    let mut combined = bytes::BytesMut::with_capacity(capacity);
    for event in events.drain(..) {
        combined.extend_from_slice(&event);
    }
    Some(combined.freeze())
}
