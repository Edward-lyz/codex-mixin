//! Folds Mixin's staged instructions into the outbound Responses body.
//!
//! - message items Mixin appends carry [`INTERNAL_SYSTEM_MARKER`];
//! - system text Mixin contributes without a message item lives in the
//!   body-level [`INTERNAL_INSTRUCTIONS_FIELD`] until this module folds it back.
//!
//! [`apply`] runs once per outbound provider request, before the protocol
//! conversion, so every wire protocol sees the same instructions.

use serde_json::{Value, json};

use crate::context::guidance::with_guidance;

/// Marks an `input` item as injected by Mixin itself.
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

/// Appends Mixin's staged instructions to the client instructions and removes
/// the bookkeeping marker from input items.
pub(super) fn apply(body: &mut Value) {
    let internal = body
        .as_object_mut()
        .and_then(|fields| fields.remove(INTERNAL_INSTRUCTIONS_FIELD))
        .and_then(|value| match value {
            Value::String(text) => Some(text),
            _ => None,
        });
    if let Some(internal) = internal {
        let existing = body
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_owned);
        body["instructions"] = Value::String(with_guidance(existing.as_deref(), &internal));
    }
    clear_markers(body);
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
