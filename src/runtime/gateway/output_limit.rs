//! Provider-specific output-token ceilings learned at runtime.
//!
//! When a client omits `max_output_tokens`, the gateway first uses the model
//! ceiling supplied by the provider or models.dev, then the conservative
//! unknown-model default. Hosts can still cap the same model differently, so
//! a rejection that names a smaller ceiling teaches the gateway that
//! provider-model limit for later requests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use serde_json::Value;

use crate::error::GatewayError;
use crate::protocol::ResponseStream;

/// Smallest ceiling worth learning. A smaller number in an error message is
/// almost certainly not an output limit (a status code, a parameter index).
const MINIMUM_LEARNED_LIMIT: u64 = 1024;

#[derive(Debug, Default)]
pub(crate) struct OutputLimitMemory {
    limits: Mutex<HashMap<(String, String), u64>>,
}

impl OutputLimitMemory {
    pub(super) fn for_unchanged_providers(
        &self,
        unchanged: &std::collections::HashSet<String>,
    ) -> Self {
        let limits = self
            .limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|((provider, _), _)| unchanged.contains(provider))
            .map(|(key, value)| (key.clone(), *value))
            .collect();
        Self {
            limits: Mutex::new(limits),
        }
    }

    /// Default `max_tokens` for a provider model: the learned ceiling when it
    /// is lower than the resolved model capability or unknown-model default.
    pub(crate) fn default_for(&self, provider_id: &str, model: &str, configured: u64) -> u64 {
        let limits = self
            .limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        limits
            .get(&(provider_id.to_owned(), model.to_ascii_lowercase()))
            .map_or(configured, |&learned| learned.min(configured))
    }

    /// The Anthropic mapper emits whole (possibly coalesced) local SSE frames.
    /// A successful HTTP handshake may still be followed by a stream failure.
    pub(super) fn learn_on_completion(
        self: &Arc<Self>,
        stream: ResponseStream,
        provider: String,
        model: String,
        limit: u64,
    ) -> ResponseStream {
        let memory = Arc::clone(self);
        stream
            .inspect(move |result| {
                if result.as_ref().is_ok_and(|chunk| {
                    chunk
                        .split(|&b| b == b'\n')
                        .any(|line| line == b"event: response.completed")
                }) {
                    memory.record(&provider, &model, limit);
                }
            })
            .boxed()
    }

    fn record(&self, provider_id: &str, model: &str, limit: u64) {
        let mut limits = self
            .limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // An older successful request can finish after a tighter limit was learned.
        limits
            .entry((provider_id.to_owned(), model.to_ascii_lowercase()))
            .and_modify(|old| *old = (*old).min(limit))
            .or_insert(limit);
    }
}

/// Classify only a pre-stream parameter refusal. A mislabeled 529 becomes a
/// client error even when an explicit limit or the retry bound forbids a resend.
pub(super) fn rejected_ceiling(error: &mut GatewayError, requested: u64) -> Option<u64> {
    let GatewayError::UpstreamStatus { status, body, .. } = error else {
        return None;
    };
    let code = status.as_u16();
    if !matches!(code, 400 | 413 | 422 | 529) {
        return None;
    }
    if let Some((budget, limit)) = thinking_output_ceiling(body) {
        if code == 529 {
            *error = GatewayError::BadRequest(format!(
                "upstream reported thinking.budget_tokens ({budget}) exceeds the maximum model output limit ({limit})"
            ));
        }
        return (budget <= requested && limit < requested).then_some(limit);
    }
    (code != 529)
        .then(|| output_limit_from_error(body, requested))
        .flatten()
}

// Match the rejection itself, never a field or a number elsewhere in the
// envelope. A cap on thinking alone does not establish a total output limit.
fn thinking_output_ceiling(body: &str) -> Option<(u64, u64)> {
    if !body.contains("thinking.budget_tokens") {
        return None;
    }
    let json = serde_json::from_str::<Value>(body).ok();
    let message = match json.as_ref() {
        Some(v) => v
            .pointer("/error/message")
            .or_else(|| v.get("message"))?
            .as_str()?,
        None => body,
    };
    let (budget, limit) = message
        .trim()
        .trim_end_matches('.')
        .strip_prefix("thinking.budget_tokens (")?
        .strip_suffix(')')?
        .split_once(") exceeds the maximum model output limit (")?;
    let (budget, limit) = (budget.parse::<u64>().ok()?, limit.parse::<u64>().ok()?);
    (limit > 0 && budget > limit).then_some((budget, limit))
}

/// Extract the provider's output-token ceiling from a rejection of a request
/// that asked for `requested` tokens. Returns `None` unless the message is
/// about the output limit alone and names a ceiling below the request, so
/// context-window overflows and unrelated validation errors are never
/// mistaken for an output limit.
fn output_limit_from_error(message: &str, requested: u64) -> Option<u64> {
    let lower = message.to_ascii_lowercase();
    let names_output_limit = [
        "max_tokens",
        "max_output_tokens",
        "max tokens",
        "output tokens",
        // Baidu OneAPI: "Requested token count exceeds the configured maximum
        // output length of 131072 tokens." No max_tokens spelling.
        "output length",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    let names_context = ["context", "prompt", "input"]
        .iter()
        .any(|needle| lower.contains(needle));
    if !names_output_limit || names_context {
        return None;
    }
    numbers(&lower)
        .filter(|&value| (MINIMUM_LEARNED_LIMIT..requested).contains(&value))
        .max()
}

fn numbers(text: &str) -> impl Iterator<Item = u64> + '_ {
    text.split(|character: char| {
        !(character.is_ascii_digit() || character == '_' || character == ',')
    })
    .filter_map(|token| {
        let digits = token.replace(['_', ','], "");
        (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
    })
}
