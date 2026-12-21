use super::types::{
    CritiqueVerdict, FusionCascadeDetail, FusionCriticStatus, FusionCritiqueMember, FusionDetail,
    RenderedFusionDetail,
};
use super::*;

const CASCADE_RESULT_TITLE: &str = "Fusion \u{00b7} Cascade Review";
const CRITIQUE_RESULTS_TITLE: &str = "Fusion \u{00b7} Critique Review";

fn encode_sse(event: &str, payload: &Value) -> Option<Bytes> {
    match encode_event(event, payload) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            tracing::error!(event, error = %error, "failed to encode fusion SSE event");
            None
        }
    }
}

pub(super) fn progress_event(profile: &FusionProfile, delta: &str) -> Bytes {
    let model = profile.model_slug();
    // Planning precedes response.created. In final-only mode, send a comment
    // instead of a reasoning delta without an active output item. Serialize the
    // status to keep line breaks in model names out of the SSE framing.
    if !profile.show_intermediate_results {
        let status = json!({"item_id": "fusion_progress", "model": model, "delta": delta});
        return Bytes::from(format!(": {status}\n\n"));
    }
    encode_sse(
        "response.reasoning_summary_text.delta",
        &json!({
            "type": "response.reasoning_summary_text.delta",
            "item_id": "fusion_progress",
            "output_index": 0,
            "summary_index": 0,
            "delta": delta,
            "model": model
        }),
    )
    .unwrap_or_default()
}

pub(super) fn render_fusion_details(details: &[FusionDetail]) -> Vec<RenderedFusionDetail> {
    details
        .iter()
        .enumerate()
        .map(|(output_index, detail)| {
            let item_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
            let text = format!("## {}\n\n{}", detail.title, detail.text);
            let completed_item = json!({
                "id": item_id,
                "type": "message",
                "status": "completed",
                "role": "assistant",
                "content": [{"type": "output_text", "text": text, "annotations": []}]
            });
            let mut events = Vec::with_capacity(6);
            for (name, payload) in [
                (
                    "response.output_item.added",
                    json!({
                        "type": "response.output_item.added",
                        "output_index": output_index,
                        "item": {
                            "id": item_id,
                            "type": "message",
                            "status": "in_progress",
                            "role": "assistant",
                            "content": []
                        }
                    }),
                ),
                (
                    "response.content_part.added",
                    json!({
                        "type": "response.content_part.added",
                        "item_id": item_id,
                        "output_index": output_index,
                        "content_index": 0,
                        "part": {"type": "output_text", "text": "", "annotations": []}
                    }),
                ),
                (
                    "response.output_text.delta",
                    json!({
                        "type": "response.output_text.delta",
                        "item_id": item_id,
                        "output_index": output_index,
                        "content_index": 0,
                        "delta": text
                    }),
                ),
                (
                    "response.output_text.done",
                    json!({
                        "type": "response.output_text.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "content_index": 0,
                        "text": text
                    }),
                ),
                (
                    "response.content_part.done",
                    json!({
                        "type": "response.content_part.done",
                        "item_id": item_id,
                        "output_index": output_index,
                        "content_index": 0,
                        "part": {"type": "output_text", "text": text, "annotations": []}
                    }),
                ),
                (
                    "response.output_item.done",
                    json!({
                        "type": "response.output_item.done",
                        "output_index": output_index,
                        "item": completed_item
                    }),
                ),
            ] {
                if let Some(bytes) = encode_sse(name, &payload) {
                    events.push(bytes);
                }
            }
            RenderedFusionDetail {
                item: completed_item,
                events,
            }
        })
        .collect()
}

pub(super) struct ReplayedResponse {
    pub(super) events: Vec<Bytes>,
    pub(super) response: Value,
    pub(super) call_ids: Vec<String>,
}

/// Replays an already-collected Responses object (for an accepted Cascade draft
/// or an approved Critique draft) as a complete, valid OpenAI Responses SSE
/// event stream, including messages, tool calls, reasoning, usage, and any
/// intermediate Fusion details. Returns the same normalized response without
/// display-only detail items for context replay and tool continuation routing.
pub(super) fn replay_collected_response(
    collected: &crate::protocol::CollectedResponse,
    downstream_model: &str,
    details: &[FusionDetail],
) -> ReplayedResponse {
    let rendered_details = render_fusion_details(details);
    let detail_count = rendered_details.len();
    let response_id = collected
        .response
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("resp_{}", uuid::Uuid::new_v4().simple()));

    let mut events = Vec::new();
    if let Some(bytes) = encode_sse(
        "response.created",
        &json!({
            "type": "response.created",
            "response": {
                "id": response_id,
                "object": "response",
                "status": "in_progress",
                "model": downstream_model,
                "output": []
            }
        }),
    ) {
        events.push(bytes);
    }

    for detail in &rendered_details {
        events.extend(detail.events.iter().cloned());
    }

    let normalized_items: Vec<Value> = collected
        .output_items()
        .iter()
        .map(normalize_replayed_item)
        .collect();
    let call_ids = normalized_items
        .iter()
        .filter(|item| {
            matches!(
                item.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call" | "tool_search_call")
            )
        })
        .filter_map(|item| item.get("call_id").and_then(Value::as_str))
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned)
        .collect();
    for (idx, item) in normalized_items.iter().enumerate() {
        let output_index = detail_count + idx;
        emit_replayed_output_item(&mut events, output_index, item);
    }

    let is_incomplete = super::analysis::is_incomplete_response(collected);
    let terminal_status = if is_incomplete {
        "incomplete"
    } else {
        "completed"
    };
    let terminal_event = if is_incomplete {
        "response.incomplete"
    } else {
        "response.completed"
    };

    let mut terminal_response = collected.response.clone();
    if let Some(object) = terminal_response.as_object_mut() {
        object.insert("id".to_owned(), Value::String(response_id.clone()));
        object
            .entry("object".to_owned())
            .or_insert_with(|| Value::String("response".to_owned()));
        object.insert(
            "status".to_owned(),
            Value::String(terminal_status.to_owned()),
        );
        object.insert(
            "model".to_owned(),
            Value::String(downstream_model.to_owned()),
        );
        let mut combined_output =
            Vec::with_capacity(rendered_details.len() + normalized_items.len());
        combined_output.extend(rendered_details.iter().map(|detail| detail.item.clone()));
        combined_output.extend(normalized_items);
        object.insert("output".to_owned(), Value::Array(combined_output));
    }
    if let Some(bytes) = encode_sse(
        terminal_event,
        &json!({
            "type": terminal_event,
            "response": &terminal_response
        }),
    ) {
        events.push(bytes);
    }
    if detail_count > 0
        && let Some(output) = terminal_response
            .get_mut("output")
            .and_then(Value::as_array_mut)
    {
        output.drain(..detail_count);
    }
    ReplayedResponse {
        events,
        response: terminal_response,
        call_ids,
    }
}

/// Ensures every replayed output item has a stable non-empty `id` (and
/// `call_id` for tool calls, plus `output_text` part types for messages)
/// so downstream Responses, Anthropic, Chat, and Gemini converters match added,
/// done, and completed items without duplication or missing-id errors.
fn normalize_replayed_item(item: &Value) -> Value {
    let mut normalized = item.clone();
    let Some(object) = normalized.as_object_mut() else {
        return normalized;
    };
    let item_id = object
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("item_{}", uuid::Uuid::new_v4().simple()));
    object.insert("id".to_owned(), Value::String(item_id.clone()));

    match object.get("type").and_then(Value::as_str) {
        Some("function_call" | "custom_tool_call" | "tool_search_call") => {
            let needs_call_id = object
                .get("call_id")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty);
            if needs_call_id {
                object.insert("call_id".to_owned(), Value::String(item_id));
            }
        }
        Some("message") => {
            if let Some(parts) = object.get_mut("content").and_then(Value::as_array_mut) {
                for part in parts {
                    if let Some(part_obj) = part.as_object_mut()
                        && part_obj.get("type").and_then(Value::as_str) == Some("text")
                    {
                        part_obj.insert("type".to_owned(), Value::String("output_text".to_owned()));
                        part_obj
                            .entry("annotations".to_owned())
                            .or_insert_with(|| json!([]));
                    }
                }
            }
        }
        _ => {}
    }
    normalized
}

fn emit_replayed_output_item(events: &mut Vec<Bytes>, output_index: usize, item: &Value) {
    let item_id = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .unwrap_or("item_replayed");

    match item.get("type").and_then(Value::as_str) {
        Some("message") => emit_replayed_message_item(events, output_index, item_id, item),
        Some("function_call") => emit_replayed_function_call(events, output_index, item_id, item),
        _ => {
            if let Some(bytes) = encode_sse(
                "response.output_item.added",
                &json!({
                    "type": "response.output_item.added",
                    "output_index": output_index,
                    "item": item
                }),
            ) {
                events.push(bytes);
            }
            if let Some(bytes) = encode_sse(
                "response.output_item.done",
                &json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": item
                }),
            ) {
                events.push(bytes);
            }
        }
    }
}

fn emit_replayed_message_item(
    events: &mut Vec<Bytes>,
    output_index: usize,
    item_id: &str,
    item: &Value,
) {
    let role = item
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("assistant");
    if let Some(bytes) = encode_sse(
        "response.output_item.added",
        &json!({
            "type": "response.output_item.added",
            "output_index": output_index,
            "item": {
                "id": item_id,
                "type": "message",
                "status": "in_progress",
                "role": role,
                "content": []
            }
        }),
    ) {
        events.push(bytes);
    }
    if let Some(parts) = item.get("content").and_then(Value::as_array) {
        for (content_index, part) in parts.iter().enumerate() {
            if matches!(
                part.get("type").and_then(Value::as_str),
                Some("output_text" | "text")
            ) {
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                let annotations = part
                    .get("annotations")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                for (name, payload) in [
                    (
                        "response.content_part.added",
                        json!({
                            "type": "response.content_part.added",
                            "item_id": item_id,
                            "output_index": output_index,
                            "content_index": content_index,
                            "part": {"type": "output_text", "text": "", "annotations": annotations}
                        }),
                    ),
                    (
                        "response.output_text.delta",
                        json!({
                            "type": "response.output_text.delta",
                            "item_id": item_id,
                            "output_index": output_index,
                            "content_index": content_index,
                            "delta": text
                        }),
                    ),
                    (
                        "response.output_text.done",
                        json!({
                            "type": "response.output_text.done",
                            "item_id": item_id,
                            "output_index": output_index,
                            "content_index": content_index,
                            "text": text
                        }),
                    ),
                    (
                        "response.content_part.done",
                        json!({
                            "type": "response.content_part.done",
                            "item_id": item_id,
                            "output_index": output_index,
                            "content_index": content_index,
                            "part": part
                        }),
                    ),
                ] {
                    if let Some(bytes) = encode_sse(name, &payload) {
                        events.push(bytes);
                    }
                }
            }
        }
    }
    if let Some(bytes) = encode_sse(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": output_index,
            "item": item
        }),
    ) {
        events.push(bytes);
    }
}

fn emit_replayed_function_call(
    events: &mut Vec<Bytes>,
    output_index: usize,
    item_id: &str,
    item: &Value,
) {
    let call_id = item
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or(item_id);
    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
    let arguments = item
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or("{}");
    for (event_name, payload) in [
        (
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": {
                    "id": item_id,
                    "type": "function_call",
                    "status": "in_progress",
                    "call_id": call_id,
                    "name": name,
                    "arguments": ""
                }
            }),
        ),
        (
            "response.function_call_arguments.delta",
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": item_id,
                "output_index": output_index,
                "delta": arguments
            }),
        ),
        (
            "response.function_call_arguments.done",
            json!({
                "type": "response.function_call_arguments.done",
                "item_id": item_id,
                "output_index": output_index,
                "arguments": arguments
            }),
        ),
        (
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": item
            }),
        ),
    ] {
        if let Some(bytes) = encode_sse(event_name, &payload) {
            events.push(bytes);
        }
    }
}

pub(super) fn cascade_result_detail(cascade: &FusionCascadeDetail) -> FusionDetail {
    let score_text = cascade
        .score
        .map(|score| format!("{score}/5 (threshold {})", cascade.threshold))
        .unwrap_or_else(|| format!("unavailable (threshold {})", cascade.threshold));
    let outcome = if cascade.accepted {
        "Accepted draft".to_owned()
    } else if let Some(repair) = &cascade.repair_model {
        format!("Escalated to <code>{}</code>", escape_html(repair))
    } else {
        "Escalated".to_owned()
    };
    FusionDetail {
        title: CASCADE_RESULT_TITLE.to_owned(),
        text: format!(
            "**Rule:** <code>{}</code> \u{00b7} **Draft:** <code>{}</code> \u{00b7} **Judge:** <code>{}</code>\n\n**Score:** {score_text} \u{00b7} **Outcome:** {outcome}\n\n{}",
            escape_html(&cascade.rule_id),
            escape_html(&cascade.draft_model),
            escape_html(&cascade.judge_model),
            cascade.summary
        ),
    }
}

pub(super) fn critique_results_detail(
    rule_id: &str,
    root_model: &str,
    outcome: &str,
    critics: &[FusionCritiqueMember],
) -> FusionDetail {
    let rows = critics
        .iter()
        .map(|critic| {
            let (status, summary) = match (critic.status, critic.verdict) {
                (FusionCriticStatus::Completed, Some(CritiqueVerdict::Approve)) => {
                    ("Approved", "Show review")
                }
                (FusionCriticStatus::Completed, Some(CritiqueVerdict::Revise)) => {
                    ("Revise", "Show review")
                }
                (FusionCriticStatus::Completed, None) => ("Completed", "Show review"),
                (FusionCriticStatus::Failed, _) => ("Failed", "Show error"),
            };
            format!(
                "| {} | <code>{}</code> | {status} | <details><summary>{summary}</summary><br>{}</details> |",
                critic.index + 1,
                escape_table_cell(&critic.model),
                escape_table_cell(&critic.text)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    FusionDetail {
        title: CRITIQUE_RESULTS_TITLE.to_owned(),
        text: format!(
            "**Rule:** <code>{}</code> \u{00b7} **Root:** <code>{}</code> \u{00b7} **Outcome:** {outcome}\n\n| # | Critic Model | Verdict | Review |\n| --: | --- | --- | --- |\n{rows}",
            escape_html(rule_id),
            escape_html(root_model),
        ),
    }
}

pub(super) fn escape_html(value: &str) -> String {
    escape_markup(value, false)
}

fn escape_table_cell(value: &str) -> String {
    escape_markup(value, true)
}

fn escape_markup(value: &str, table_cell: bool) -> String {
    let mut escaped = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            '|' if table_cell => escaped.push_str("&#124;"),
            '\r' if table_cell => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                escaped.push_str("<br>");
            }
            '\n' if table_cell => escaped.push_str("<br>"),
            _ => escaped.push(character),
        }
    }
    escaped
}

pub(super) fn patch_final_event(
    payload: &mut Value,
    output_offset: u64,
    detail_items: &[Value],
    downstream_model: &str,
) {
    if let Some(output_index) = payload.get_mut("output_index")
        && let Some(index) = output_index.as_u64()
    {
        *output_index = json!(index + output_offset);
    }
    if let Some(response) = payload.get_mut("response") {
        response["model"] = Value::String(downstream_model.to_owned());
    }
    if !matches!(
        payload.get("type").and_then(Value::as_str),
        Some("response.completed" | "response.failed" | "response.incomplete")
    ) {
        return;
    }
    let Some(output) = payload
        .get_mut("response")
        .and_then(|response| response.get_mut("output"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let final_items = std::mem::take(output);
    output.reserve(detail_items.len() + final_items.len());
    output.extend_from_slice(detail_items);
    output.extend(final_items);
}

pub(super) fn failed_event(model: &str, message: &str) -> Bytes {
    encode_sse(
        "response.failed",
        &crate::protocol::sse::response_failed_payload(None, Some(model), message, "server_error"),
    )
    .unwrap_or_default()
}
