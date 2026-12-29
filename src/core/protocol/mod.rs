//! Translation between the downstream Codex Responses protocol and the
//! upstream provider protocols.
//!
//! convert: Responses requests -> Anthropic Messages requests.
//! openai_chat: Responses requests -> OpenAI Chat Completions requests.
//! gemini: Responses requests -> Google Gemini requests.
//! openai_events: upstream Anthropic / OpenAI Chat / Gemini streams -> Responses
//! SSE events.
//! sse: SSE encode/decode primitives shared by every stream.
//! compaction: self-contained conversation-summary tokens that survive
//! provider switches.
//! model_reasoning: per-model reasoning-effort mapping.

pub mod anthropic;
pub(crate) mod anthropic_compat;
pub(crate) mod call_ids;
pub(crate) mod chat_compat;
pub(crate) mod compaction;
pub mod convert;
pub mod gemini;
pub(crate) mod kiro;
pub mod model_reasoning;
pub mod openai_chat;
pub mod openai_events;
pub mod sse;
mod types;

pub use types::{ProviderProtocol, ThinkingMode};

/// Extracts cached prompt/input read tokens from an upstream `usage` object
/// using a single canonical precedence shared by protocol mappers and the
/// gateway usage ledger.
pub fn extract_cached_read_tokens(usage: &Value) -> Option<u64> {
    let nested_cached = |parent: &str| {
        usage
            .get(parent)
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64)
    };
    let field = |name: &str| usage.get(name).and_then(Value::as_u64);
    let candidates = [
        field("cache_read_input_tokens"),
        field("prompt_cache_hit_tokens"),
        nested_cached("prompt_tokens_details"),
        nested_cached("input_tokens_details"),
        field("cached_tokens"),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|tokens| *tokens > 0)
        .or_else(|| candidates.into_iter().flatten().next())
}

use std::convert::Infallible;

use bytes::Bytes;
use futures_util::stream::BoxStream;
use serde_json::Value;

/// A stream of Responses-protocol SSE bytes.
pub type ResponseStream = BoxStream<'static, Result<Bytes, Infallible>>;

/// A fully drained Responses stream.
#[derive(Clone, Debug)]
pub struct CollectedResponse {
    pub response: Value,
}

impl CollectedResponse {
    pub(crate) fn output_items(&self) -> &[Value] {
        self.response
            .get("output")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub(crate) fn output_text(&self) -> String {
        self.output_items()
            .iter()
            .flat_map(|item| {
                item.get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
            })
            .filter_map(|part| {
                matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("output_text" | "text")
                )
                .then(|| part.get("text").and_then(Value::as_str))
                .flatten()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}
