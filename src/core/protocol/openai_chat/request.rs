use std::collections::HashSet;

use super::content::{append_input_item, relocate_tool_message_images};
use super::tools::convert_tools;
use super::*;
use crate::protocol::compaction::SecretSource;

#[derive(Clone, Debug)]
pub struct ConvertedChatRequest {
    pub request: Value,
    pub tool_names: ToolNameMap,
}

pub(crate) fn responses_to_openai_chat(
    body: &Value,
    model_override: Option<&str>,
    compaction_secret: SecretSource<'_>,
) -> Result<ConvertedChatRequest, GatewayError> {
    let model = match model_override {
        Some(model) => model.to_owned(),
        None => body
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| GatewayError::BadRequest("missing model".to_owned()))?
            .to_owned(),
    };
    let mut messages = Vec::new();
    if let Some(instructions) = body
        .get("instructions")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        messages.push(json!({"role":"system","content":instructions}));
    }
    match body.get("input") {
        Some(Value::String(text)) => messages.push(json!({"role":"user","content":text})),
        Some(Value::Array(items)) => {
            let replay_model = body.get("model").and_then(Value::as_str);
            // Preserve raw turn boundaries even if a model step (for example
            // opaque reasoning) emits no Chat message. A leading reasoning
            // item can still share the next assistant's tool calls.
            for segment in items.chunk_by(|_, next| continues_tool_exchange(next)) {
                let start = messages.len();
                for item in segment {
                    append_input_item(item, &mut messages, replay_model, compaction_secret)?;
                }
                group_tool_results(&mut messages[start..]);
            }
        }
        Some(_) => {
            return Err(GatewayError::BadRequest(
                "input must be a string or array".to_owned(),
            ));
        }
        None => return Err(GatewayError::BadRequest("missing input".to_owned())),
    }
    if messages.is_empty() {
        return Err(GatewayError::BadRequest(
            "request has no OpenAI-compatible messages".to_owned(),
        ));
    }
    relocate_tool_message_images(&mut messages);
    let active_tools = collect_active_tools(body)?;
    let (mut tools, tool_names) = convert_tools(Some(&active_tools))?;
    if crate::protocol::gemini::is_gemini_model(&model) {
        let function_declaration_count = tools
            .iter()
            .filter(|tool| tool.get("function").is_some())
            .count();
        crate::protocol::gemini::validate_gemini_function_declaration_limit(
            &model,
            function_declaration_count,
        )?;
        for tool in &mut tools {
            if let Some(schema) = tool
                .get_mut("function")
                .and_then(|func| func.get_mut("parameters"))
            {
                crate::protocol::gemini::normalize_gemini_nullable_schema(schema);
            }
        }
    }
    let mut request = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true}
    });
    if let Some(max_tokens) = body.get("max_output_tokens").and_then(Value::as_u64) {
        request["max_tokens"] = json!(max_tokens);
    }
    if let Some(temperature) = body.get("temperature") {
        request["temperature"] = temperature.clone();
    }
    if let Some(top_p) = body.get("top_p") {
        request["top_p"] = top_p.clone();
    }
    if let Some(top_k) = body.get("top_k") {
        request["top_k"] = top_k.clone();
    }
    if let Some(reasoning_effort) = body.pointer("/reasoning/effort").and_then(Value::as_str) {
        request["reasoning_effort"] = Value::String(reasoning_effort.to_owned());
    }
    if let Some(format) = body.get("text").and_then(|text| text.get("format")) {
        match format.get("type").and_then(Value::as_str) {
            None | Some("text") => {}
            Some("json_schema") => {
                let name = format
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("structured_output");
                let schema = format.get("schema").ok_or_else(|| {
                    GatewayError::BadRequest("text.format json_schema missing schema".to_owned())
                })?;
                request["response_format"] = json!({
                    "type":"json_schema",
                    "json_schema":{
                        "name":name,
                        "strict":format.get("strict").and_then(Value::as_bool).unwrap_or(true),
                        "schema":schema
                    }
                });
            }
            Some(other) => {
                return Err(GatewayError::BadRequest(format!(
                    "unsupported text format for OpenAI chat upstream: {other}"
                )));
            }
        }
    }
    if let Some(service_tier) = body.get("service_tier").and_then(Value::as_str) {
        request["service_tier"] = json!(if service_tier == "fast" {
            "priority"
        } else {
            service_tier
        });
    }
    if !tools.is_empty() {
        if let Some(tool_choice) = body.get("tool_choice") {
            request["tool_choice"] = if tool_choice.get("type").and_then(Value::as_str)
                == Some("function")
            {
                let name = tool_choice
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        GatewayError::BadRequest(
                            "Responses function tool_choice missing name".to_owned(),
                        )
                    })?;
                json!({"type":"function","function":{"name":name}})
            } else {
                tool_choice.clone()
            };
        }
        if let Some(parallel_tool_calls) = body.get("parallel_tool_calls").and_then(Value::as_bool)
        {
            request["parallel_tool_calls"] = json!(parallel_tool_calls);
        }
        request["tools"] = Value::Array(tools);
    }
    Ok(ConvertedChatRequest {
        request,
        tool_names,
    })
}

// Only client tool calls, their results and developer/system notices can
// continue an exchange. Treat other items as boundaries before conversion.
fn continues_tool_exchange(item: &Value) -> bool {
    match item["type"].as_str() {
        Some(
            "function_call"
            | "custom_tool_call"
            | "function_call_output"
            | "custom_tool_call_output",
        ) => true,
        Some("tool_search_call" | "tool_search_output") => item["execution"] == "client",
        Some("message") | None => {
            item.get("content").is_some()
                && matches!(item["role"].as_str(), Some("developer" | "system"))
        }
        _ => false,
    }
}

// Codex can put a developer resize notice between two tool results. Chat
// requires all replies adjacent to the assistant, before image relocation.
// Only move notices in a complete, unambiguous exchange. Stable ordering
// preserves the order of both the results and the notices.
fn group_tool_results(messages: &mut [Value]) {
    let is_tool = |message: &Value| message["role"] == "tool";
    for turn in messages.chunk_by_mut(|_, next| is_tool(next) || next["role"] == "system") {
        let Some((assistant, replies)) = turn.split_first_mut() else {
            continue;
        };
        let Some(calls) = assistant["tool_calls"].as_array() else {
            continue;
        };
        if !replies.iter().skip_while(|m| is_tool(m)).any(is_tool) {
            continue;
        }
        let mut pending: HashSet<_> = calls
            .iter()
            .filter_map(|call| call["id"].as_str())
            .filter(|id| !id.is_empty())
            .collect();
        if pending.len() == calls.len()
            && replies.iter().filter(|m| is_tool(m)).all(|reply| {
                reply["tool_call_id"]
                    .as_str()
                    .is_some_and(|id| pending.remove(id))
            })
            && pending.is_empty()
        {
            replies.sort_by_key(|message| !is_tool(message));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_secret() -> Result<String, GatewayError> {
        Ok("test-secret".to_owned())
    }

    #[test]
    fn normalizes_nullable_union_schema_and_limits_tools_for_gemini() {
        let body = json!({
            "model": "google/gemini-2.5-pro",
            "input": "hello",
            "tools": [{
                "type": "function",
                "name": "imagegen",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "n": {"type": ["integer", "null"]}
                    }
                }
            }]
        });
        let converted = responses_to_openai_chat(&body, None, &test_secret).unwrap();
        let schema = &converted.request["tools"][0]["function"]["parameters"];
        assert_eq!(schema["properties"]["n"]["type"], "integer");
        assert_eq!(schema["properties"]["n"]["nullable"], true);

        let over_tools: Vec<Value> = (0..129)
            .map(|i| {
                json!({
                    "type": "function",
                    "name": format!("tool_{i}"),
                    "parameters": {"type": "object"}
                })
            })
            .collect();
        let err = responses_to_openai_chat(
            &json!({
                "model": "Gemini 4 Neon",
                "input": "hello",
                "tools": over_tools,
            }),
            None,
            &test_secret,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("128"), "{err}");
    }
}
