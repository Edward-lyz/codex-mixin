//! Applies the provider's system-prompt policy to an outbound Responses body.
//!
//! Providers may replace the client's system prompt with their own (see
//! [`SystemPromptPolicy`]). Instructions Mixin injects itself must survive that
//! replacement, so they are marked while the body is still being built:
//!
//! - message items Mixin appends carry [`INTERNAL_SYSTEM_MARKER`];
//! - system text Mixin contributes without a message item lives in the
//!   body-level [`INTERNAL_INSTRUCTIONS_FIELD`] until this module folds it back.
//!
//! [`apply`] runs once per outbound provider request, before the protocol
//! conversion, so every wire protocol sees the decision.
//!
//! Under a replacing policy the system block belongs to the provider and an
//! upstream prompt cache only holds while that block stays byte identical, so
//! marked messages are re-roled to `user` and extend the appended conversation
//! instead of growing the system block every round.

use serde_json::{Value, json};

use crate::context::guidance::with_guidance;
use crate::provider::SystemPromptPolicy;

/// Marks an `input` item as injected by Mixin itself. A replacing policy keeps
/// marked items and drops every other system/developer message.
pub(crate) const INTERNAL_SYSTEM_MARKER: &str = "__mixin_internal_system";

/// Body field carrying system text Mixin injects without a message item.
pub(crate) const INTERNAL_INSTRUCTIONS_FIELD: &str = "__mixin_internal_instructions";

/// Builds a marked message item carrying Mixin's own instructions.
pub(crate) fn internal_message(role: &str, text: impl Into<String>) -> Value {
    json!({
        "type": "message",
        "role": role,
        "content": [{"type": "input_text", "text": text.into()}],
        INTERNAL_SYSTEM_MARKER: true,
    })
}

/// Rewrites `body` in place: `Passthrough` restores the historical layout, while
/// `Replace` swaps the client system prompt for the provider's own and keeps the
/// instructions Mixin injected.
pub(super) fn apply(body: &mut Value, policy: SystemPromptPolicy) {
    let internal = body
        .as_object_mut()
        .and_then(|fields| fields.remove(INTERNAL_INSTRUCTIONS_FIELD))
        .and_then(|value| match value {
            Value::String(text) => Some(text),
            _ => None,
        });
    match policy {
        SystemPromptPolicy::Passthrough => {
            if let Some(internal) = internal {
                let existing = body
                    .get("instructions")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                body["instructions"] = Value::String(with_guidance(existing.as_deref(), &internal));
            }
        }
        SystemPromptPolicy::Replace(prompt) => {
            let instructions = match internal {
                Some(internal) => format!("{prompt}\n\n{internal}"),
                None => prompt.to_owned(),
            };
            body["instructions"] = Value::String(instructions);
            // The policy exists to remove the client prompt, so its system and
            // developer messages go; marked items were injected by Mixin.
            if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
                input.retain(is_kept_by_replacement);
                // The provider owns the system block now, and an upstream cache
                // only survives while that block stays byte identical. Mixin's
                // own notes change every round, so they move to the appended
                // message region: a longer prompt still reuses the prefix,
                // a longer system block does not.
                for item in input.iter_mut() {
                    if matches!(
                        item.get("role").and_then(Value::as_str),
                        Some("system" | "developer")
                    ) {
                        item["role"] = Value::String("user".to_owned());
                    }
                }
            }
        }
    }
    clear_markers(body);
}

fn is_kept_by_replacement(item: &Value) -> bool {
    item.get(INTERNAL_SYSTEM_MARKER).is_some()
        || !matches!(
            item.get("role").and_then(Value::as_str),
            Some("system" | "developer")
        )
}

/// The marker is bookkeeping for this module only; providers ignore unknown
/// item fields, but the outbound body stays clean without it.
fn clear_markers(body: &mut Value) {
    for item in body
        .get_mut("input")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(fields) = item.as_object_mut() {
            fields.remove(INTERNAL_SYSTEM_MARKER);
        }
    }
}
