//! Gemini Developer API ingress. Reject semantics Responses cannot preserve.
//!
//! Wire contract: https://ai.google.dev/api/generate-content
//! CLI API-key transport: google-gemini/gemini-cli packages/core/src/core/contentGenerator.ts.
//! Sampling and thinking use canonical options across protocols. Exact Gemini
//! generation options survive a Gemini upstream roundtrip. Inline images use
//! Responses image inputs. Other media, server tools, caching and CloudCode
//! still require their own supported wire contracts.
use crate::error::GatewayError;
use crate::protocol::sse::SseDecoder;
use crate::protocol::{CollectedResponse, ResponseStream};
use base64::{engine::general_purpose::STANDARD, read::DecoderReader};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::Read;

fn bad(message: impl Into<String>) -> GatewayError {
    GatewayError::BadRequest(message.into())
}
fn fields(value: &Value, allowed: &[&str], context: &str) -> Result<(), GatewayError> {
    let object = value
        .as_object()
        .ok_or_else(|| bad(format!("{context} must be an object")))?;
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(bad(format!("unsupported {context} field: {key}")));
        }
    }
    Ok(())
}
fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str, GatewayError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad(format!("missing or invalid {key}")))
}

fn inline_image(blob: &Value) -> Result<Value, GatewayError> {
    let mime_type = string(blob, "mimeType")?;
    if !matches!(
        mime_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) {
        return Err(bad(
            "inlineData.mimeType must be image/png, image/jpeg, image/gif or image/webp",
        ));
    }
    let data = string(blob, "data")?;
    let mut decoder = DecoderReader::new(data.as_bytes(), &STANDARD);
    let mut header = [0; 12];
    decoder
        .read_exact(&mut header)
        .map_err(|_| bad("inlineData.data must be a valid base64-encoded image"))?;
    if !image::guess_format(&header).is_ok_and(|format| format.to_mime_type() == mime_type) {
        return Err(bad("inlineData.mimeType does not match the image data"));
    }
    std::io::copy(&mut decoder, &mut std::io::sink())
        .map_err(|_| bad("inlineData.data must be valid base64"))?;
    Ok(json!({"type":"input_image", "image_url":format!("data:{mime_type};base64,{data}")}))
}

// Gemini FunctionResponse.parts belongs to its call, unlike an inlineData
// sibling in the user turn. Keep the existing text-only wire shape for [].
fn function_output(response: &Value, output: &Value) -> Result<Value, GatewayError> {
    let parts = match response.get("parts") {
        None => &[][..],
        Some(Value::Array(parts)) => parts.as_slice(),
        Some(_) => return Err(bad("functionResponse.parts must be an array")),
    };
    if parts.is_empty() {
        return Ok(Value::String(output.to_string()));
    }
    let mut content = Vec::with_capacity(parts.len() + 1);
    content.push(json!({"type":"input_text", "text":output.to_string()}));
    for part in parts {
        fields(
            part,
            &["inlineData", "mediaResolution"],
            "functionResponse part",
        )?;
        let blob = part
            .get("inlineData")
            .ok_or_else(|| bad("functionResponse part requires inlineData"))?;
        fields(
            blob,
            &["mimeType", "data", "displayName"],
            "functionResponse inlineData",
        )?;
        if blob.get("displayName").is_some() {
            // Responses has no image filename field. Keep the label adjacent
            // to the image so a reference in the result can still identify it.
            content.push(json!({"type":"input_text","text":string(blob, "displayName")?}));
        }
        content.push(inline_image(blob)?);
    }
    Ok(Value::Array(content))
}

pub(crate) fn to_responses(body: &Value, model: &str) -> Result<Value, GatewayError> {
    fields(
        body,
        &[
            "contents",
            "systemInstruction",
            "tools",
            "toolConfig",
            "generationConfig",
        ],
        "request",
    )?;
    if model.is_empty() {
        return Err(bad("missing model"));
    }
    let mut converted = json!({"model":model,"stream":true,"store":false});
    if let Some(system) = body.get("systemInstruction") {
        fields(system, &["role", "parts"], "systemInstruction")?;
        let parts = system
            .get("parts")
            .and_then(Value::as_array)
            .ok_or_else(|| bad("systemInstruction.parts must be an array"))?;
        let mut texts = Vec::with_capacity(parts.len());
        for part in parts {
            fields(part, &["text"], "systemInstruction part")?;
            let text = part
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| bad("systemInstruction requires text"))?;
            texts.push(text);
        }
        // The Codex backend expects the system prompt in `instructions`.
        converted["instructions"] = Value::String(texts.join("\n\n"));
    }
    let mut input = Vec::new();
    let mut pending: Vec<(String, String)> = Vec::new();
    let contents = body
        .get("contents")
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
        .ok_or_else(|| bad("contents must be a nonempty array"))?;
    let mut has_image = false;
    for (turn, content) in contents.iter().enumerate() {
        fields(content, &["role", "parts"], "content")?;
        let role = match content.get("role") {
            None => "user",
            Some(role) => role
                .as_str()
                .ok_or_else(|| bad("content role must be a string"))?,
        };
        if !matches!(role, "user" | "model") {
            return Err(bad("content role must be user or model"));
        }
        let parts = content
            .get("parts")
            .and_then(Value::as_array)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| bad("parts must be a nonempty array"))?;
        for (index, part) in parts.iter().enumerate() {
            // Gemini's optional mediaResolution on Part and FunctionResponsePart
            // hints at a token budget. Responses uses the upstream image defaults.
            fields(
                part,
                &[
                    "text",
                    "inlineData",
                    "functionCall",
                    "functionResponse",
                    "thoughtSignature",
                    "mediaResolution",
                ],
                "part",
            )?;
            let count = ["text", "inlineData", "functionCall", "functionResponse"]
                .iter()
                .filter(|key| part.get(**key).is_some())
                .count();
            if count != 1 {
                return Err(bad(
                    "part requires exactly one of text/inlineData/functionCall/functionResponse",
                ));
            }
            if let Some(text) = part.get("text") {
                if part.get("thoughtSignature").is_some() {
                    return Err(bad("signed text replay is not supported"));
                }
                let text = text
                    .as_str()
                    .ok_or_else(|| bad("part.text must be a string"))?;
                input.push(json!({"type":"message", "role":if role == "model" {"assistant"} else {"user"}, "content":[{"type":if role == "model" {"output_text"} else {"input_text"}, "text":text}]}));
            } else if let Some(blob) = part.get("inlineData") {
                if role != "user" || part.get("thoughtSignature").is_some() {
                    return Err(bad("inlineData requires an unsigned user part"));
                }
                fields(blob, &["mimeType", "data"], "inlineData")?;
                has_image = true;
                let mut message = json!({"type":"message", "role":"user"});
                // Responses requires detail on message images, while images
                // in a function output use a separate, optional-detail shape.
                let mut image = inline_image(blob)?;
                image["detail"] = json!("auto");
                message["content"] = Value::Array(vec![image]);
                input.push(message);
            } else if let Some(call) = part.get("functionCall") {
                if role != "model" {
                    return Err(bad("functionCall requires model role"));
                }
                fields(call, &["name", "args", "id"], "functionCall")?;
                let name = string(call, "name")?;
                let args = call
                    .get("args")
                    .filter(|a| a.is_object())
                    .ok_or_else(|| bad("functionCall.args must be an object"))?;
                let id = match call.get("id") {
                    Some(_) => string(call, "id")?.to_owned(),
                    None => format!("gemini_{turn}_{index}"),
                };
                if pending.iter().any(|(pending_id, _)| pending_id == &id) {
                    return Err(bad("duplicate pending functionCall id"));
                }
                let mut item = json!({"type":"function_call", "call_id":id, "name":name, "arguments":args.to_string()});
                if let Some(signature) = part.get("thoughtSignature") {
                    if !signature.is_string() {
                        return Err(bad("thoughtSignature must be a string"));
                    }
                    item["thoughtSignature"] = signature.clone();
                }
                input.push(item);
                pending.push((id, name.to_owned()));
            } else if let Some(response) = part.get("functionResponse") {
                // Antigravity CLI echoes the call's thoughtSignature onto the response part and
                // may place the response in a model-role content. function_call_output carries
                // neither a role nor a signature, so both are dropped; the call id still pairs it.
                if part
                    .get("thoughtSignature")
                    .is_some_and(|signature| !signature.is_string())
                {
                    return Err(bad("thoughtSignature must be a string"));
                }
                fields(
                    response,
                    &["name", "response", "id", "parts"],
                    "functionResponse",
                )?;
                let name = string(response, "name")?;
                let output = response
                    .get("response")
                    .filter(|r| r.is_object())
                    .ok_or_else(|| bad("functionResponse.response must be an object"))?;
                let id = response
                    .get("id")
                    .map(|_| string(response, "id"))
                    .transpose()?;
                let matches: Vec<_> = pending
                    .iter()
                    .enumerate()
                    .filter(|(_, (call_id, call_name))| {
                        call_name == name && id.is_none_or(|id| id == call_id)
                    })
                    .map(|(i, _)| i)
                    .collect();
                if matches.len() != 1 {
                    return Err(bad(
                        "functionResponse must match one pending call; use id for parallel same-name calls",
                    ));
                }
                let (id, _) = pending.remove(matches[0]);
                let output = function_output(response, output)?;
                has_image |= output.is_array();
                let mut item = json!({"type":"function_call_output", "call_id":id});
                item["output"] = output;
                input.push(item);
            }
        }
    }
    if has_image {
        // A user turn can span multiple Gemini contents. Anthropic and Chat
        // Completions need its tool results together before text and images.
        for turn in
            input.split_mut(|item| item["role"] == "assistant" || item["type"] == "function_call")
        {
            if turn.iter().any(|item| {
                item["content"][0]["type"] == "input_image" || item["output"].is_array()
            }) {
                turn.sort_by_key(|item| item["type"] != "function_call_output");
            }
        }
    }
    converted["input"] = Value::Array(input);
    options(body, &mut converted)?;
    Ok(converted)
}

fn generation_options(body: &Value, converted: &mut Value) -> Result<(), GatewayError> {
    if let Some(config) = body.get("generationConfig") {
        fields(
            config,
            &[
                "temperature",
                "topP",
                "topK",
                "maxOutputTokens",
                "candidateCount",
                "thinkingConfig",
                "responseMimeType",
                "responseJsonSchema",
            ],
            "generationConfig",
        )?;
        if config.get("candidateCount").is_some_and(|v| v != &json!(1)) {
            return Err(bad("only candidateCount=1 is supported"));
        }
        for (source, target, max) in [("temperature", "temperature", 2.0), ("topP", "top_p", 1.0)] {
            if let Some(value) = config.get(source) {
                if value.as_f64().is_none_or(|n| !(0.0..=max).contains(&n)) {
                    return Err(bad(format!("invalid {source}")));
                }
                converted[target] = value.clone();
            }
        }
        if let Some(value) = config.get("maxOutputTokens") {
            if value.as_u64().is_none_or(|n| n == 0) {
                return Err(bad("maxOutputTokens must be positive"));
            }
            converted["max_output_tokens"] = value.clone();
        }
        if let Some(value) = config.get("topK") {
            if value.as_u64().is_none_or(|n| n == 0) {
                return Err(bad("topK must be a positive integer"));
            }
            converted["top_k"] = value.clone();
        }
        output_options(config, converted)?;
        thinking_options(config, converted)?;
        converted["__mixin_gemini_generation_config"] = config.clone();
    }
    Ok(())
}

fn output_options(config: &Value, converted: &mut Value) -> Result<(), GatewayError> {
    let mime = config.get("responseMimeType");
    let schema = config.get("responseJsonSchema");
    if mime.is_none() && schema.is_none() {
        return Ok(());
    }
    match (mime.and_then(Value::as_str), schema) {
        (Some("text/plain"), None) => Ok(()),
        (Some("application/json"), Some(schema)) if schema.is_object() => {
            // Gemini permits optional properties. Keep the schema verbatim
            // and avoid imposing OpenAI's stricter required-property rules.
            converted["text"] = json!({"format":{
                "type":"json_schema", "name":"structured_output", "strict":false, "schema":schema
            }});
            Ok(())
        }
        (Some("application/json"), _) => Err(bad(
            "this gateway requires a responseJsonSchema object for application/json output",
        )),
        (_, Some(_)) => Err(bad(
            "responseJsonSchema requires responseMimeType application/json",
        )),
        _ => Err(bad("unsupported responseMimeType")),
    }
}

fn thinking_options(config: &Value, converted: &mut Value) -> Result<(), GatewayError> {
    if let Some(thinking) = config.get("thinkingConfig") {
        fields(
            thinking,
            &["includeThoughts", "thinkingBudget", "thinkingLevel"],
            "thinkingConfig",
        )?;
        if thinking
            .get("includeThoughts")
            .is_some_and(|v| !v.is_boolean())
        {
            return Err(bad("includeThoughts must be a boolean"));
        }
        if thinking.get("thinkingBudget").is_some() && thinking.get("thinkingLevel").is_some() {
            return Err(bad(
                "thinkingBudget and thinkingLevel are mutually exclusive",
            ));
        }
        let effort = if let Some(budget) = thinking.get("thinkingBudget") {
            match budget.as_i64() {
                Some(-1) => "medium",
                Some(0) => "none",
                Some(1..=2048) => "low",
                Some(2049..=8192) => "medium",
                Some(8193..) => "high",
                _ => return Err(bad("thinkingBudget must be -1 or nonnegative")),
            }
        } else if let Some(level) = thinking.get("thinkingLevel") {
            match level.as_str() {
                Some("MINIMAL" | "minimal") => "minimal",
                Some("LOW" | "low") => "low",
                Some("MEDIUM" | "medium") => "medium",
                Some("HIGH" | "high") => "high",
                // Antigravity CLI also sends these extended reasoning levels.
                Some("XHIGH" | "xhigh") => "xhigh",
                Some("MAX" | "max") => "max",
                _ => return Err(bad("invalid thinkingLevel")),
            }
        } else {
            "medium"
        };
        converted["reasoning"] = json!({"effort":effort});
        if thinking.get("includeThoughts").and_then(Value::as_bool) == Some(true) {
            converted["reasoning"]["summary"] = json!("auto");
        }
    }
    Ok(())
}

fn options(body: &Value, converted: &mut Value) -> Result<(), GatewayError> {
    generation_options(body, converted)?;
    if let Some(tools) = body.get("tools") {
        let tools = tools
            .as_array()
            .ok_or_else(|| bad("tools must be an array"))?;
        let mut mapped = Vec::new();
        let mut names = HashSet::new();
        let mut json_schema_names = serde_json::Map::new();
        for tool in tools {
            fields(tool, &["functionDeclarations"], "tool")?;
            let declarations = tool
                .get("functionDeclarations")
                .and_then(Value::as_array)
                .ok_or_else(|| bad("tool requires functionDeclarations"))?;
            for declaration in declarations {
                fields(
                    declaration,
                    &["name", "description", "parameters", "parametersJsonSchema"],
                    "function declaration",
                )?;
                let name = string(declaration, "name")?;
                if !names.insert(name) {
                    return Err(bad("duplicate function declaration"));
                }
                let schema = function_parameters(declaration)?;
                if declaration.get("parametersJsonSchema").is_some() {
                    json_schema_names.insert(name.to_owned(), Value::Bool(true));
                }
                let mut function = json!({"type":"function", "name":name,"parameters":schema});
                if let Some(description) = declaration.get("description") {
                    if !description.is_string() {
                        return Err(bad("description must be a string"));
                    }
                    function["description"] = description.clone();
                }
                mapped.push(function);
            }
        }
        converted["tools"] = json!(mapped);
        if !json_schema_names.is_empty() {
            // Keep dialect information in the existing Gemini-only sidecar.
            // A canonical Responses function must not carry private fields.
            let config = &mut converted["__mixin_gemini_generation_config"];
            let explicit = config.is_object();
            config[super::JSON_SCHEMA_FUNCTIONS] = json!({
                "names":json_schema_names, "explicitConfig":explicit
            });
        }
    }
    if let Some(config) = body.get("toolConfig") {
        fields(config, &["functionCallingConfig"], "toolConfig")?;
        let config = config
            .get("functionCallingConfig")
            .ok_or_else(|| bad("missing functionCallingConfig"))?;
        fields(
            config,
            &["mode", "allowedFunctionNames"],
            "functionCallingConfig",
        )?;
        let mode = string(config, "mode")?;
        converted["tool_choice"] = match mode {
            "AUTO" => json!("auto"),
            "NONE" => json!("none"),
            "ANY" => {
                if converted["tools"].as_array().is_none_or(Vec::is_empty) {
                    return Err(bad("ANY requires a declared function"));
                }
                json!("required")
            }
            _ => return Err(bad("unsupported function calling mode")),
        };
        if let Some(names) = config.get("allowedFunctionNames") {
            let names = names
                .as_array()
                .ok_or_else(|| bad("allowedFunctionNames must be an array"))?;
            if mode != "ANY" || names.is_empty() {
                return Err(bad(
                    "allowedFunctionNames requires ANY and at least one name",
                ));
            }
            let allowed = names
                .iter()
                .map(|name| {
                    name.as_str()
                        .filter(|name| !name.is_empty())
                        .ok_or_else(|| bad("invalid allowedFunctionNames"))
                })
                .collect::<Result<HashSet<_>, _>>()?;
            // A required choice alone cannot express a subset on every wire.
            // Filter in declaration order before any provider renames tools.
            let tools = converted["tools"]
                .as_array_mut()
                .ok_or_else(|| bad("ANY requires a declared function"))?;
            tools.retain(|tool| {
                tool["name"]
                    .as_str()
                    .is_some_and(|name| allowed.contains(name))
            });
            if tools.len() != allowed.len() {
                return Err(bad("allowed function is not declared"));
            }
            if let [tool] = tools.as_slice() {
                converted["tool_choice"] = json!({"type":"function", "name":tool["name"]});
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SchemaDialect {
    Gemini,
    Json,
}

fn function_parameters(declaration: &Value) -> Result<Value, GatewayError> {
    let (mut schema, dialect) = match (
        declaration.get("parameters"),
        declaration.get("parametersJsonSchema"),
    ) {
        (Some(_), Some(_)) => {
            return Err(bad(
                "parameters and parametersJsonSchema are mutually exclusive",
            ));
        }
        (Some(parameters), None) => (parameters.clone(), SchemaDialect::Gemini),
        (None, Some(schema)) => {
            if !schema.is_object() || schema.get("type").is_some_and(|kind| kind != "object") {
                return Err(bad("parametersJsonSchema must describe an object"));
            }
            (schema.clone(), SchemaDialect::Json)
        }
        (None, None) => return Ok(json!({"type":"object","properties":{}})),
    };
    normalize_schema(&mut schema, dialect)?;
    Ok(schema)
}

fn valid_schema_type(name: &str) -> bool {
    matches!(
        name,
        "object" | "array" | "string" | "integer" | "number" | "boolean" | "null"
    )
}

// FunctionDeclaration.parameters uses Gemini type enums and nullable.
// parametersJsonSchema already carries JSON Schema, including type unions.
fn normalize_schema(schema: &mut Value, dialect: SchemaDialect) -> Result<(), GatewayError> {
    if dialect == SchemaDialect::Json && schema.is_boolean() {
        return Ok(());
    }
    if !schema.is_object() {
        return Err(bad("function parameters must be a schema object"));
    }
    if let Some(kind) = schema.get_mut("type") {
        match kind {
            Value::String(name) => {
                if dialect == SchemaDialect::Gemini {
                    name.make_ascii_lowercase();
                }
                if !valid_schema_type(name) {
                    return Err(bad("unsupported schema type"));
                }
            }
            Value::Array(types) if dialect == SchemaDialect::Json && !types.is_empty() => {
                let mut seen = HashSet::new();
                for value in types.iter() {
                    let name = value
                        .as_str()
                        .ok_or_else(|| bad("invalid JSON Schema type"))?;
                    if !valid_schema_type(name) || !seen.insert(name) {
                        return Err(bad("invalid or duplicate JSON Schema type"));
                    }
                }
            }
            _ => return Err(bad("invalid schema type")),
        }
    }
    if dialect == SchemaDialect::Gemini
        && let Some(nullable) = schema.as_object_mut().and_then(|o| o.remove("nullable"))
    {
        if !nullable.is_boolean() {
            return Err(bad("schema nullable must be boolean"));
        }
        if nullable == true {
            let original = std::mem::take(schema);
            *schema = json!({"anyOf":[original,{"type":"null"}]});
        }
    }
    if let Some(properties) = schema.get_mut("properties") {
        for value in properties
            .as_object_mut()
            .ok_or_else(|| bad("schema properties must be an object"))?
            .values_mut()
        {
            normalize_schema(value, dialect)?;
        }
    }
    if let Some(items) = schema.get_mut("items") {
        normalize_schema(items, dialect)?;
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = schema.get_mut(key) {
            for branch in branches
                .as_array_mut()
                .ok_or_else(|| bad("schema alternatives must be arrays"))?
            {
                normalize_schema(branch, dialect)?;
            }
        }
    }
    Ok(())
}

fn metadata(usage: &Value) -> Value {
    let input = usage["input_tokens"].as_u64().unwrap_or(0);
    let output = usage["output_tokens"].as_u64().unwrap_or(0);
    let thoughts = usage
        .pointer("/output_tokens_details/reasoning_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({"promptTokenCount":input,"candidatesTokenCount":output.saturating_sub(thoughts),"totalTokenCount":input.saturating_add(output),
        "cachedContentTokenCount":usage.pointer("/input_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0),
        "thoughtsTokenCount":thoughts})
}
fn item_parts(item: &Value) -> Result<Vec<Value>, GatewayError> {
    match item["type"].as_str() {
        Some("function_call") => {
            let args: Value = serde_json::from_str(string(item, "arguments")?)
                .map_err(|_| bad("upstream returned invalid function arguments"))?;
            if !args.is_object() {
                return Err(bad("upstream function arguments are not an object"));
            }
            let mut part = json!({"functionCall":{"id":string(item,"call_id")?,"name":string(item,"name")?,"args":args}});
            if let Some(signature) = item.get("thoughtSignature") {
                part["thoughtSignature"] = signature.clone();
            } else if item["call_id"]
                .as_str()
                .is_some_and(|id| id.contains("_ts_"))
            {
                part["thoughtSignature"] = json!(super::extract_thought_signature(item, true));
            }
            Ok(vec![part])
        }
        Some("message") => {
            let mut parts = Vec::new();
            for content in item["content"].as_array().into_iter().flatten() {
                if content["type"] != "output_text" {
                    return Err(bad("unsupported upstream message content"));
                }
                let text = content["text"]
                    .as_str()
                    .ok_or_else(|| bad("invalid upstream text"))?;
                parts.push(json!({"text":text}));
            }
            Ok(parts)
        }
        Some("reasoning") => {
            let mut parts = Vec::new();
            for summary in item["summary"].as_array().into_iter().flatten() {
                parts.push(json!({"text":string(summary,"text")?,"thought":true}));
            }
            Ok(parts)
        }
        _ => Err(bad("unsupported upstream output item")),
    }
}
fn response(parts: Vec<Value>, model: &str) -> Value {
    json!({"candidates":[{"index":0,"content":{"role":"model","parts":parts}}],"modelVersion":model})
}
fn finish(response: &Value) -> Result<&'static str, GatewayError> {
    match response
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str)
    {
        Some("max_output_tokens") => Ok("MAX_TOKENS"),
        Some(_) => Err(bad("upstream response incomplete")),
        None => Ok("STOP"),
    }
}
pub(crate) fn from_collected(
    collected: CollectedResponse,
    model: &str,
) -> Result<Value, GatewayError> {
    let mut parts = Vec::new();
    for item in collected.output_items() {
        parts.extend(item_parts(item).map_err(|error| GatewayError::Upstream(error.to_string()))?);
    }
    let mut mapped = response(parts, model);
    mapped["candidates"][0]["finishReason"] = json!(finish(&collected.response)?);
    mapped["usageMetadata"] = metadata(collected.response.get("usage").unwrap_or(&Value::Null));
    Ok(mapped)
}
fn data(payload: Value) -> Bytes {
    Bytes::from(format!("data: {payload}\n\n"))
}
fn stream_error() -> Bytes {
    data(
        json!({"error":{"code":502,"status":"INTERNAL","message":"Invalid or incomplete upstream response"}}),
    )
}

pub(crate) fn to_gemini_stream(upstream: ResponseStream, model: String) -> ResponseStream {
    async_stream::stream! {
        let mut upstream = upstream;
        let mut decoder = SseDecoder::default();
        let mut text_seen = HashSet::new();
        let mut items_seen = HashSet::new();
        // Gemini functionCall.args must be an object, so only complete calls can be emitted.
        let mut calls: HashSet<String> = HashSet::new();
        while let Some(chunk) = upstream.next().await {
            let bytes = match chunk { Ok(bytes) => bytes, Err(never) => match never {} };
            for event in decoder.push(&bytes) {
                if event.data == "[DONE]" { continue; }
                let payload: Value = match serde_json::from_str(&event.data) { Ok(payload) => payload, Err(_) => { yield Ok(stream_error()); return; } };
                // The SSE default name carries no Responses event type.
                let kind = event.event.as_deref()
                    .filter(|name| !matches!(*name, "" | "message"))
                    .or_else(|| payload["type"].as_str()).unwrap_or("");
                match kind {
                    "response.output_text.delta" | "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                        let Some(text) = payload["delta"].as_str() else { yield Ok(stream_error()); return; };
                        text_seen.insert(payload["item_id"].as_str().unwrap_or("").to_owned());
                        let mut part = json!({"text":text});
                        if kind != "response.output_text.delta" { part["thought"] = json!(true); }
                        yield Ok(data(response(vec![part], &model)));
                    }
                    "response.output_item.added" => {
                        let item = &payload["item"];
                        if item["type"] == "function_call" {
                            let Some(id) = item["id"].as_str() else { yield Ok(stream_error()); return; };
                            calls.insert(id.to_owned());
                        }
                    }
                    "response.function_call_arguments.delta" => {
                        let id = payload["item_id"].as_str().unwrap_or("");
                        if !calls.contains(id) || !payload["delta"].is_string() { yield Ok(stream_error()); return; }
                    }
                    "response.output_item.done" => {
                        let item = &payload["item"];
                        let id = item["id"].as_str().unwrap_or("").to_owned();
                        calls.remove(&id);
                        if items_seen.insert(id.clone()) && !text_seen.contains(&id) {
                            match item_parts(item) { Ok(parts) if !parts.is_empty() => yield Ok(data(response(parts,&model))), Ok(_) => {}, Err(_) => {yield Ok(stream_error()); return;} }
                        }
                    }
                    "response.completed" | "response.incomplete" => {
                        let terminal = &payload["response"];
                        if kind == "response.incomplete" && terminal.pointer("/incomplete_details/reason").and_then(Value::as_str) != Some("max_output_tokens") { yield Ok(stream_error()); return; }
                        let reason = match finish(terminal) { Ok(reason) => reason, Err(_) => {yield Ok(stream_error()); return;} };
                        for item in terminal["output"].as_array().into_iter().flatten() {
                            let id = item["id"].as_str().unwrap_or("").to_owned();
                            calls.remove(&id);
                            if items_seen.insert(id.clone()) && !text_seen.contains(&id) {
                                match item_parts(item) { Ok(parts) if !parts.is_empty() => yield Ok(data(response(parts,&model))), Ok(_) => {}, Err(_) => {yield Ok(stream_error()); return;} }
                            }
                        }
                        if !calls.is_empty() { yield Ok(stream_error()); return; }
                        let mut mapped = response(Vec::new(), &model);
                        mapped["candidates"][0]["finishReason"] = json!(reason);
                        mapped["usageMetadata"] = metadata(&terminal["usage"]);
                        yield Ok(data(mapped));
                        return;
                    }
                    "response.failed" | "error" => { yield Ok(stream_error()); return; }
                    _ => {}
                }
            }
        }
        yield Ok(stream_error());
    }.boxed()
}
