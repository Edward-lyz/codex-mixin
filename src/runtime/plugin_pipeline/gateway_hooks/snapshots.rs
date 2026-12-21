//! SSE deltas and terminal snapshots represent the same text. Reconstruct
//! only fields touched by an onEvent callback; an untouched (or snapshot-only)
//! item stays byte-for-byte meaningful to the next callback.
use super::MAX_EVENT_BYTES;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Snapshots {
    fields: HashMap<(u64, u64, &'static str), Field>,
    bytes: usize,
}

#[derive(Default)]
struct Field {
    text: String,
    changed: bool,
}

pub(super) struct Delta {
    key: (u64, u64, &'static str),
    original: String,
}

impl Snapshots {
    pub(super) fn prepare(&self, event: &mut Value) -> Option<Delta> {
        let output = event["output_index"].as_u64().unwrap_or_default();
        let part = event["content_index"].as_u64().unwrap_or_default();
        let field = match event["type"].as_str()? {
            "response.output_text.delta" => "text",
            "response.function_call_arguments.delta" => "arguments",
            "response.custom_tool_call_input.delta" => "input",
            "response.output_text.done" => {
                self.apply(output, part, "text", event);
                return None;
            }
            "response.function_call_arguments.done" => {
                self.apply(output, 0, "arguments", event);
                return None;
            }
            "response.custom_tool_call_input.done" => {
                self.apply(output, 0, "input", event);
                return None;
            }
            "response.content_part.done" => {
                self.apply(output, part, "text", &mut event["part"]);
                return None;
            }
            "response.output_item.done" => {
                self.item(output, &mut event["item"]);
                return None;
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                if let Some(items) = event
                    .pointer_mut("/response/output")
                    .and_then(Value::as_array_mut)
                {
                    for (i, item) in items.iter_mut().enumerate() {
                        self.item(i as u64, item);
                    }
                }
                return None;
            }
            _ => return None,
        };
        Some(Delta {
            key: (output, part, field),
            original: event["delta"].as_str()?.to_owned(),
        })
    }

    pub(super) fn record(&mut self, delta: Delta, value: Option<&Value>) -> bool {
        let text = match value {
            Some(body) => match body["delta"].as_str() {
                Some(text) => text,
                None => return false,
            },
            None => "",
        };
        // Match the RPC byte budget and the existing per-stream channel limit.
        self.bytes = self.bytes.saturating_add(text.len());
        if self.bytes > MAX_EVENT_BYTES
            || (self.fields.len() >= 1024 && !self.fields.contains_key(&delta.key))
        {
            return false;
        }
        let field = self.fields.entry(delta.key).or_default();
        field.changed |= text != delta.original;
        field.text.push_str(text);
        true
    }

    fn apply(&self, output: u64, part: u64, key: &'static str, value: &mut Value) {
        if let Some(field) = self.fields.get(&(output, part, key))
            && field.changed
            && value[key].is_string()
        {
            value[key] = Value::String(field.text.clone());
        }
    }

    fn item(&self, output: u64, item: &mut Value) {
        self.apply(output, 0, "arguments", item);
        self.apply(output, 0, "input", item);
        if let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) {
            for (i, part) in parts.iter_mut().enumerate() {
                self.apply(output, i as u64, "text", part);
            }
        }
    }
}
