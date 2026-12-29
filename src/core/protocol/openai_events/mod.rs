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
mod browser_completion;
mod chat_reasoning;
mod chat_tools;
mod gemini;
mod openai_chat;
mod state;

pub use anthropic::map_anthropic_sse;
pub(crate) use anthropic::{
    anthropic_error_name, anthropic_event_data, anthropic_output_truncated,
    map_anthropic_sse_with_image_routes,
};
pub(crate) use browser_completion::browser_completion_convention;
pub use gemini::map_gemini_sse;
pub(crate) use gemini::map_gemini_sse_with_image_routes;
pub(crate) use openai_chat::{map_openai_chat_sse, map_openai_chat_sse_with_usage};

// Model identifiers are telemetry labels, not arbitrary server-supplied payloads.
const MAX_REPORTED_MODEL_BYTES: usize = 256;

#[derive(Clone, Debug, Default)]
pub(crate) struct UpstreamAttemptSnapshot {
    pub(crate) reported_model: Option<String>,
    // The mapper can consume several upstream frames before yielding a
    // downstream delta. Preserve the first identity for the delivery guard,
    // independently of the final name used for passive telemetry.
    first_model: Option<String>,
    // An empty filtered/truncated answer is final even while the mapper is
    // waiting for an optional Chat usage trailer.
    incomplete: bool,
    pub(crate) usage: Option<(bool, bool)>,
}

/// Internal metadata kept separate from the compatibility wire payload.
#[derive(Clone, Debug, Default)]
pub(crate) struct UpstreamAttemptMetadata(
    std::sync::Arc<std::sync::Mutex<UpstreamAttemptSnapshot>>,
    Option<std::sync::Arc<tokio::sync::Notify>>,
);

impl UpstreamAttemptMetadata {
    pub(crate) fn guarded() -> Self {
        Self(Default::default(), Some(Default::default()))
    }

    pub(crate) async fn wait_for_prefix(&self, accept_identity: bool) -> Option<String> {
        loop {
            let snapshot = self.snapshot();
            if snapshot.incomplete || (accept_identity && snapshot.first_model.is_some()) {
                return snapshot.first_model;
            }
            if let Some(ready) = &self.1 {
                ready.notified().await;
            } else {
                std::future::pending::<()>().await;
            }
        }
    }

    fn note_incomplete(&self) {
        if let Some(ready) = &self.1 {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .incomplete = true;
            ready.notify_one();
        }
    }

    pub(crate) fn first_seen(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first_model
            .clone()
    }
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
        if let (Some(ready), Some(name)) = (&self.1, model)
            && metadata.first_model.is_none()
        {
            metadata.first_model = Some(name.to_owned());
            ready.notify_one();
        }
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
