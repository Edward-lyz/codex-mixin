use super::*;

/// Returns `true` for OpenAI Responses message items, including the shorthand
/// form (`{ "role": "user", "content": ... }`) emitted by clients such as Pi
/// that omit `"type": "message"`.
pub(super) fn is_message_item(item: &Value) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("message") => true,
        None => item.get("role").and_then(Value::as_str).is_some(),
        _ => false,
    }
}

/// Fusion runs on every new user turn of a session: the planner chooses Single,
/// Cascade, or Critique. For multi-step tool loops, tool continuations stay on
/// the active model uninterrupted until the final answer gate is reached.
pub fn should_fuse_turn(body: &Value) -> bool {
    if let Some(input) = body.get("input").and_then(Value::as_str) {
        return !input.trim().is_empty();
    }
    for item in input_items(body).rev() {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call_output" | "custom_tool_call_output" | "tool_search_output") => {
                return false;
            }
            Some("function_call" | "custom_tool_call" | "tool_search_call") => return false,
            _ if is_message_item(item) => match item.get("role").and_then(Value::as_str) {
                Some("user") => return true,
                Some("assistant") => return false,
                _ => {}
            },
            _ => {}
        }
    }
    false
}

pub(super) fn input_items(body: &Value) -> impl DoubleEndedIterator<Item = &Value> {
    body.get("input")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}
