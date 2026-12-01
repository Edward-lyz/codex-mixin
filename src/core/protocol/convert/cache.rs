//! Anthropic prompt-cache breakpoints for converted requests.
//!
//! Anthropic Messages caches a prefix only when the request opts in with a
//! `cache_control` breakpoint, and the Responses, Chat Completions and Gemini
//! clients Mixin accepts have no field that expresses one. Without a breakpoint
//! every round re-bills a byte-identical prefix as fresh input.

use serde_json::{Value, json};

const CACHE_CONTROL: &str = "cache_control";

/// Block types Anthropic accepts a `cache_control` breakpoint on inside a
/// message. `thinking` and `redacted_thinking` blocks reject one, so a
/// transcript that ends on reasoning keeps the previous breakpoint instead.
const CACHEABLE_BLOCK_TYPES: [&str; 6] = [
    "text",
    "image",
    "document",
    "tool_use",
    "tool_result",
    "search_result",
];

/// Leaves one ephemeral breakpoint at the end of each cacheable prefix region:
/// the last client-defined tool, the last system block and the last cacheable
/// message content block.
///
/// Three of the four allowed breakpoints are used, so a converted request still
/// fits alongside a client that starts sending its own. A body that already
/// carries `cache_control` came from a native Messages client that manages its
/// own breakpoints, so it is left untouched.
pub(crate) fn add_anthropic_cache_breakpoints(body: &mut Value) {
    if has_cache_control(body) {
        return;
    }
    let tools = body.get_mut("tools").and_then(Value::as_array_mut);
    if let Some(tool) = tools.into_iter().flatten().rev().find(|tool| {
        tool.is_object()
            && matches!(
                tool.get("type").and_then(Value::as_str),
                None | Some("custom" | "function")
            )
    }) {
        mark(tool);
    }
    let system_block = body
        .get_mut("system")
        .and_then(Value::as_array_mut)
        .and_then(|blocks| blocks.iter_mut().rev().find(|block| block.is_object()));
    if let Some(block) = system_block {
        mark(block);
    }
    let messages = body.get_mut("messages").and_then(Value::as_array_mut);
    let last_cacheable = messages.and_then(|messages| {
        messages.iter_mut().rev().find_map(|message| {
            message
                .get_mut("content")
                .and_then(Value::as_array_mut)
                .and_then(|blocks| blocks.iter_mut().rev().find(|block| is_cacheable(block)))
        })
    });
    if let Some(block) = last_cacheable {
        mark(block);
    }
}

fn has_cache_control(body: &Value) -> bool {
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let system = body
        .get("system")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|message| message.get("content").and_then(Value::as_array))
        .flatten();
    tools.chain(system).chain(messages).any(|block| {
        block
            .get(CACHE_CONTROL)
            .is_some_and(|value| !value.is_null())
    })
}

/// Whether Anthropic accepts an ephemeral breakpoint on this message block.
/// Reasoning blocks reject one, and an empty text block is not a cacheable
/// prefix, so both are skipped in favour of the previous block.
fn is_cacheable(block: &Value) -> bool {
    let Some(kind) = block.get("type").and_then(Value::as_str) else {
        return block.is_object();
    };
    if !CACHEABLE_BLOCK_TYPES.contains(&kind) {
        return false;
    }
    kind != "text"
        || block
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty())
}

fn mark(block: &mut Value) {
    block[CACHE_CONTROL] = json!({ "type": "ephemeral" });
}
