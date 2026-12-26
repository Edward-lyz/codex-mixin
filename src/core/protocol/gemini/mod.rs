pub(crate) mod inbound;

use serde_json::{Value, json};

use crate::error::GatewayError;
use crate::protocol::convert::{
    ToolNameMap, collect_declared_tools, collect_translated_tools, sanitize_tool_name,
};
use crate::protocol::openai_chat::convert_tools;

pub const SKIP_THOUGHT_SIGNATURE_VALIDATOR: &str = "skip_thought_signature_validator";
pub const MAX_GEMINI_FUNCTION_DECLARATIONS: usize = 128;
const JSON_SCHEMA_FUNCTIONS: &str = "__mixin_json_schema_functions";

/// Gemini can exhaust the output limit on thoughts alone. Both counts
/// are cumulative and can arrive on separate frames.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct OutputTokens {
    candidates: Option<u64>,
    thoughts: Option<u64>,
}

impl OutputTokens {
    /// Only publish a new total if this frame reports an output counter.
    /// The second value is the newly reported reasoning portion, already
    /// included in the total.
    pub(crate) fn observe(&mut self, metadata: &Value) -> (Option<u64>, Option<u64>) {
        let count = |key: &str| metadata.get(key).and_then(Value::as_u64);
        let candidates = count("candidatesTokenCount");
        let thoughts = count("thoughtsTokenCount");
        self.candidates = candidates.or(self.candidates);
        self.thoughts = thoughts.or(self.thoughts);
        let output = candidates.or(thoughts).map(|_| {
            self.candidates
                .unwrap_or(0)
                .saturating_add(self.thoughts.unwrap_or(0))
        });
        (output, thoughts)
    }
}

/// Stable function Gemini calls to invoke a tool a client tool_search returned.
/// Gemini only calls declared functions, but every declaration is part of the
/// cached prompt prefix: adding search results to the declaration list would
/// invalidate the prefix on each search. The dispatcher stays declared in every
/// request while the discovered definitions ride in tool_search_output history.
pub(crate) const LOADED_TOOL_DISPATCHER: &str = "mixin_call_loaded_tool";

fn loaded_tool_dispatcher_declaration() -> Value {
    json!({
        "name": LOADED_TOOL_DISPATCHER,
        "description": "Invoke a client tool returned by tool_search. Pass the tool's exact name and arguments object from the search result. When the search result places the tool in a namespace, also pass that namespace name. For a custom (freeform) tool, put its input string in an `input` field of arguments. Use this for tools that are not declared directly.",
        "parameters": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Exact name of the tool from the tool_search result."},
                "namespace": {"type": "string", "description": "Namespace name when the tool_search result places this tool in a namespace; omit for a top-level tool."},
                "arguments": {"type": "object", "description": "Arguments object for that tool."}
            },
            "required": ["name", "arguments"]
        }
    })
}

fn declares_client_tool_search(tools: &Value) -> bool {
    tools.as_array().is_some_and(|tools| {
        tools
            .iter()
            .any(|tool| tool["type"] == "tool_search" && tool["execution"] == "client")
    })
}

/// Returns true when the target upstream model belongs to the Gemini family
/// (e.g. `gemini-2.5-pro`, `Gemini 4 Neon`, `google/gemini-2.5-flash`).
pub fn is_gemini_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("gemini")
}

pub(crate) fn validate_gemini_function_declaration_limit(
    model: &str,
    declaration_count: usize,
) -> Result<(), GatewayError> {
    if is_gemini_model(model) && declaration_count > MAX_GEMINI_FUNCTION_DECLARATIONS {
        return Err(GatewayError::BadRequest(format!(
            "Gemini model '{model}' supports at most {MAX_GEMINI_FUNCTION_DECLARATIONS} function declarations, but request expanded to {declaration_count}; client tool_search reserves one for its dispatcher, so reduce active tools"
        )));
    }
    Ok(())
}

/// Minimal recursive schema normalization for Gemini models routed over
/// non-native protocols (such as `/v1/messages` or `/v1/chat/completions`).
/// Converts JSON Schema type arrays (e.g. `type: ["integer", "null"]`) into
/// Gemini-compatible `type` + `nullable: true` (or `anyOf` for multi-type unions)
/// without stripping other standard JSON Schema keywords.
pub(crate) fn normalize_gemini_nullable_schema(schema: &mut Value) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };

    if let Some(types) = obj.get("type").and_then(Value::as_array) {
        let mut has_null = false;
        let mut non_null = Vec::new();
        for item in types {
            if let Some(ty) = item.as_str() {
                if ty == "null" {
                    has_null = true;
                } else if !non_null.iter().any(|existing| existing == ty) {
                    non_null.push(ty.to_owned());
                }
            }
        }
        match non_null.len() {
            0 => {
                obj.remove("type");
                if has_null {
                    obj.insert("nullable".to_owned(), json!(true));
                }
            }
            1 => {
                obj.insert("type".to_owned(), Value::String(non_null.remove(0)));
                if has_null {
                    obj.insert("nullable".to_owned(), json!(true));
                }
            }
            _ => {
                obj.remove("type");
                let variants: Vec<Value> = non_null
                    .into_iter()
                    .map(|ty| json!({ "type": ty }))
                    .collect();
                match obj.get_mut("anyOf").and_then(Value::as_array_mut) {
                    Some(existing) => existing.extend(variants),
                    None => {
                        obj.insert("anyOf".to_owned(), Value::Array(variants));
                    }
                }
                if has_null {
                    obj.insert("nullable".to_owned(), json!(true));
                }
            }
        }
    }

    for map_key in ["properties", "patternProperties", "$defs", "definitions"] {
        if let Some(map) = obj.get_mut(map_key).and_then(Value::as_object_mut) {
            for child in map.values_mut() {
                normalize_gemini_nullable_schema(child);
            }
        }
    }
    if let Some(items) = obj.get_mut("items") {
        match items {
            Value::Object(_) => normalize_gemini_nullable_schema(items),
            Value::Array(list) => {
                for child in list {
                    normalize_gemini_nullable_schema(child);
                }
            }
            _ => {}
        }
    }
    for array_key in ["prefixItems", "anyOf", "oneOf", "allOf"] {
        if let Some(list) = obj.get_mut(array_key).and_then(Value::as_array_mut) {
            for child in list {
                normalize_gemini_nullable_schema(child);
            }
        }
    }
    for single_key in ["additionalProperties", "not"] {
        if let Some(child) = obj.get_mut(single_key)
            && child.is_object()
        {
            normalize_gemini_nullable_schema(child);
        }
    }
}

pub(crate) fn encode_signature_in_call_id(base_id: &str, sig: &str, model: &str) -> String {
    if sig.is_empty() {
        return base_id.to_owned();
    }
    let clean_base = base_id
        .split_once("_ts_")
        .map_or(base_id, |(clean, _)| clean);
    if sig == SKIP_THOUGHT_SIGNATURE_VALIDATOR {
        return format!("{clean_base}_ts_{SKIP_THOUGHT_SIGNATURE_VALIDATOR}");
    }
    let family = if is_gemini_model(model) {
        "gemini"
    } else {
        "claude"
    };
    let urlsafe: String = sig
        .chars()
        .filter(|&c| c != '=')
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            other => other,
        })
        .collect();
    format!("{clean_base}_ts_{family}_{urlsafe}")
}

pub(crate) fn extract_thought_signature(item: &Value, target_is_gemini: bool) -> String {
    if target_is_gemini {
        if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
            if call_id.starts_with("toolu_") || call_id.contains("claude") {
                return SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_owned();
            }
            if let Some((_, encoded)) = call_id.split_once("_ts_")
                && encoded.starts_with("claude_")
            {
                return SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_owned();
            }
        }
        if item.get("signature").is_some()
            && item.get("thoughtSignature").is_none()
            && item.get("thought_signature").is_none()
        {
            return SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_owned();
        }
    }

    if let Some(sig) = item
        .get("thoughtSignature")
        .or_else(|| item.get("thought_signature"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return sig.to_owned();
    }

    if let Some(call_id) = item.get("call_id").and_then(Value::as_str)
        && let Some((_, encoded)) = call_id.split_once("_ts_")
    {
        if encoded == SKIP_THOUGHT_SIGNATURE_VALIDATOR {
            return SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_owned();
        }
        let encoded_sig = if let Some(stripped) = encoded.strip_prefix("gemini_") {
            stripped
        } else if let Some(stripped) = encoded.strip_prefix("claude_") {
            if target_is_gemini {
                return SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_owned();
            }
            stripped
        } else {
            encoded
        };

        if !encoded_sig.is_empty() {
            let mut b64: String = encoded_sig
                .chars()
                .map(|c| match c {
                    '-' => '+',
                    '_' => '/',
                    other => other,
                })
                .collect();
            while !b64.len().is_multiple_of(4) {
                b64.push('=');
            }
            return b64;
        }
    }

    SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_owned()
}

pub(crate) fn sanitize_thought_signatures_in_gemini_payload(payload: &mut Value) {
    let target = if let Some(req) = payload.get_mut("request") {
        req
    } else {
        payload
    };
    if let Some(contents) = target.get_mut("contents").and_then(Value::as_array_mut) {
        for content in contents {
            if let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) {
                for part in parts {
                    if part.get("functionCall").is_some() {
                        part["thoughtSignature"] = json!(SKIP_THOUGHT_SIGNATURE_VALIDATOR);
                        if let Some(obj) = part.as_object_mut() {
                            obj.remove("thought_signature");
                        }
                    } else if (part.get("thoughtSignature").is_some()
                        || part.get("thought_signature").is_some())
                        && let Some(obj) = part.as_object_mut()
                    {
                        obj.remove("thoughtSignature");
                        obj.remove("thought_signature");
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ConvertedGeminiRequest {
    pub request: Value,
    pub tool_names: ToolNameMap,
}

pub fn responses_to_gemini(
    body: &Value,
    model_override: Option<&str>,
) -> Result<ConvertedGeminiRequest, GatewayError> {
    convert_to_gemini(body, model_override, false)
}

pub(crate) fn convert_to_gemini(
    body: &Value,
    model_override: Option<&str>,
    gemini_ingress: bool,
) -> Result<ConvertedGeminiRequest, GatewayError> {
    let model = match model_override {
        Some(model) => model.to_owned(),
        None => body
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| GatewayError::BadRequest("missing model".to_owned()))?
            .to_owned(),
    };
    let is_gemini = is_gemini_model(&model);

    let mut system_parts = Vec::new();
    if let Some(instructions) = body
        .get("instructions")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        system_parts.push(json!({"text": instructions}));
    }

    let mut contents: Vec<Value> = Vec::new();

    let mut call_to_tool_name = std::collections::HashMap::new();
    if let Some(Value::Array(items)) = body.get("input") {
        for item in items {
            let item_type = item.get("type").and_then(Value::as_str);
            if matches!(item_type, Some("function_call" | "custom_tool_call"))
                && let Some(call_id) = item.get("call_id").and_then(Value::as_str)
                && let Some(name) = item.get("name").and_then(Value::as_str)
            {
                let upstream_name = item.get("namespace").and_then(Value::as_str).map_or_else(
                    || name.to_owned(),
                    |namespace| format!("{namespace}__{name}"),
                );
                let sanitized = sanitize_tool_name(&upstream_name);
                let clean_call_id = call_id
                    .split_once("_ts_")
                    .map_or(call_id, |(clean, _)| clean);
                call_to_tool_name.insert(clean_call_id.to_owned(), sanitized.clone());
                call_to_tool_name.insert(call_id.to_owned(), sanitized);
            } else if item_type == Some("tool_search_call")
                && item.get("execution").and_then(Value::as_str) == Some("client")
                && let Some(call_id) = item.get("call_id").and_then(Value::as_str)
            {
                let clean_call_id = call_id
                    .split_once("_ts_")
                    .map_or(call_id, |(clean, _)| clean);
                call_to_tool_name.insert(clean_call_id.to_owned(), "tool_search".to_owned());
                call_to_tool_name.insert(call_id.to_owned(), "tool_search".to_owned());
            }
        }
    }

    match body.get("input") {
        Some(Value::String(text)) => {
            if !text.is_empty() {
                push_part(&mut contents, "user", json!({"text": text}));
            }
        }
        Some(Value::Array(items)) => {
            // Tracked explicitly instead of inferred from `contents`: items that
            // carry no wire content (empty user text, reasoning, tool call
            // bookkeeping) leave `contents` empty while they still end the
            // leading run, and a developer message after them is history.
            let mut leading_system = true;
            for item in items {
                append_gemini_input_item(
                    item,
                    &mut contents,
                    &mut system_parts,
                    &call_to_tool_name,
                    is_gemini,
                    leading_system,
                    gemini_ingress,
                )?;
                leading_system &= is_system_message(item);
            }
        }
        Some(_) => {
            return Err(GatewayError::BadRequest(
                "input must be a string or array".to_owned(),
            ));
        }
        None => return Err(GatewayError::BadRequest("missing input".to_owned())),
    }

    if contents.is_empty() {
        return Err(GatewayError::BadRequest(
            "request has no Gemini-compatible messages".to_owned(),
        ));
    }

    let (all_active_tools, allowed_mode) = collect_translated_tools(body)?;
    let dispatches_loaded_tools = declares_client_tool_search(&all_active_tools);
    let active_tools = if dispatches_loaded_tools {
        collect_declared_tools(body)?
    } else {
        all_active_tools.clone()
    };
    let hosted_search = extract_hosted_search(&active_tools, body, &model, is_gemini)?;
    let (tools_chat, mut tool_names) = convert_tools(Some(&active_tools))?;
    // Resolve named choices against direct declarations only. A tool found
    // later via the dispatcher is not itself a declared Gemini function.
    let choice = &body["tool_choice"];
    let function_config = if hosted_search {
        // extract_hosted_search owns the native Google Search contract.
        None
    } else if let Some(name) = tool_names.selected_function(choice)? {
        Some(json!({"mode":"ANY","allowedFunctionNames":[name]}))
    } else if !tools_chat.is_empty() && matches!(choice.as_str(), Some("required" | "any")) {
        Some(json!({"mode":"ANY"}))
    } else {
        None
    };

    let mut function_declarations = build_function_declarations(body, &active_tools, tools_chat)?;
    if dispatches_loaded_tools {
        function_declarations.push(loaded_tool_dispatcher_declaration());
        // Keep every name a search returned resolvable for the dispatcher
        // mapping, without declaring any of those tools again.
        let (_, all_names) = convert_tools(Some(&all_active_tools))?;
        tool_names = all_names;
        tool_names.mark_loaded_tool_dispatcher();
    }
    validate_gemini_function_declaration_limit(&model, function_declarations.len())?;

    let generation_config = build_generation_config(body, &model)?;

    let mut request = json!({
        "contents": contents
    });
    if !system_parts.is_empty() {
        request["systemInstruction"] = json!({ "parts": system_parts });
    }
    if let Some(config) = generation_config {
        request["generationConfig"] = config;
    }
    let mut tools = Vec::new();
    if hosted_search {
        tools.push(json!({"googleSearch":{}}));
    }
    let has_function_tools = !function_declarations.is_empty();
    if has_function_tools {
        tools.push(json!({"functionDeclarations":function_declarations}));
        if allowed_mode.is_some_and(|mode| mode == "required") {
            request["toolConfig"] = json!({"functionCallingConfig":{"mode":"ANY"}});
        }
    }
    if !tools.is_empty()
        && body
            .get("tool_choice")
            .is_none_or(|choice| choice != "none")
    {
        request["tools"] = json!(tools);
        if hosted_search && has_function_tools {
            // Gemini requires tool context circulation when server and client tools mix.
            request["toolConfig"] = json!({"includeServerSideToolInvocations":true});
        } else if let Some(config) = function_config {
            request["toolConfig"] = json!({"functionCallingConfig":config});
        }
    }

    Ok(ConvertedGeminiRequest {
        request,
        tool_names,
    })
}

fn build_function_declarations(
    body: &Value,
    active_tools: &Value,
    tools_chat: Vec<Value>,
) -> Result<Vec<Value>, GatewayError> {
    // Read schemas from the active tool set, never from the sidecar. This
    // preserves filtering and changes made by the request pipeline.
    let mut json_schemas = std::collections::HashMap::new();
    if let Some(names) =
        body["__mixin_gemini_generation_config"][JSON_SCHEMA_FUNCTIONS]["names"].as_object()
    {
        for tool in active_tools.as_array().into_iter().flatten() {
            if tool["type"] == "function"
                && let Some(name) = tool["name"].as_str()
                && names.contains_key(name)
                && let Some(schema) = tool.get("parameters").filter(|s| s.is_object())
            {
                json_schemas.insert(sanitize_tool_name(name), schema);
            }
        }
    }
    let mut function_declarations = Vec::new();
    for tool in tools_chat {
        if let Some(function) = tool.get("function") {
            let name = function.get("name").cloned().unwrap_or(json!(""));
            let description = function.get("description").cloned().unwrap_or(json!(""));
            if let Some(schema) = name.as_str().and_then(|s| json_schemas.get(s)) {
                function_declarations.push(json!({
                    "name":name, "description":description, "parametersJsonSchema":schema
                }));
                continue;
            }
            let mut parameters = function.get("parameters").cloned().unwrap_or(json!({
                "type": "object",
                "properties": {}
            }));
            sanitize_gemini_schema(&mut parameters);
            function_declarations.push(json!({
                "name": name,
                "description": description,
                "parameters": parameters,
            }));
        }
    }
    if function_declarations
        .iter()
        .any(|declaration| declaration["name"] == LOADED_TOOL_DISPATCHER)
    {
        return Err(GatewayError::BadRequest(format!(
            "tool name {LOADED_TOOL_DISPATCHER} is reserved for Gemini tool search"
        )));
    }
    Ok(function_declarations)
}

fn extract_hosted_search(
    active_tools: &Value,
    body: &Value,
    model: &str,
    is_gemini: bool,
) -> Result<bool, GatewayError> {
    let mut hosted_search = false;
    for tool in active_tools.as_array().into_iter().flatten() {
        if !matches!(
            tool.get("type").and_then(Value::as_str),
            Some("web_search" | "web_search_preview")
        ) {
            continue;
        }
        if !is_gemini {
            tracing::debug!(
                "omitting unavailable hosted web_search tool for non-gemini model: {model}"
            );
            continue;
        }
        for (key, value) in tool.as_object().into_iter().flatten() {
            if key == "type" || (key == "external_web_access" && value == &Value::Bool(true)) {
                continue;
            }
            return Err(GatewayError::BadRequest(format!(
                "Google Search cannot preserve web_search option {key}"
            )));
        }
        if let Some(choice) = body.get("tool_choice")
            && choice != "auto"
            && choice != "none"
        {
            return Err(GatewayError::BadRequest(
                "Google Search cannot force a requested tool_choice".to_owned(),
            ));
        }
        hosted_search = true;
    }
    Ok(hosted_search)
}

fn build_generation_config(body: &Value, model: &str) -> Result<Option<Value>, GatewayError> {
    if let Some(config) = body
        .get("__mixin_gemini_generation_config")
        .and_then(Value::as_object)
    {
        let mut config = config.clone();
        let metadata = config.remove(JSON_SCHEMA_FUNCTIONS);
        if !config.is_empty() || metadata.is_none_or(|m| m["explicitConfig"] != false) {
            return Ok(Some(Value::Object(config)));
        }
    }
    let mut generation_config = serde_json::Map::new();
    let mut max_tokens = body
        .get("max_output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(65536);

    if let Some(temp) = body.get("temperature") {
        generation_config.insert("temperature".to_owned(), temp.clone());
    }
    if let Some(top_p) = body.get("top_p") {
        generation_config.insert("topP".to_owned(), top_p.clone());
    }
    if let Some(top_k) = body.get("top_k") {
        generation_config.insert("topK".to_owned(), top_k.clone());
    }

    let effort = body
        .pointer("/reasoning/effort")
        .and_then(Value::as_str)
        .or_else(|| {
            if model.contains("-high") {
                Some("high")
            } else if model.contains("-medium") {
                Some("medium")
            } else if model.contains("-low") {
                Some("low")
            } else if model.contains("thinking") {
                Some("medium")
            } else {
                None
            }
        });

    if let Some(effort) = effort {
        let is_gemini = is_gemini_model(model);
        let budget = if is_gemini {
            match effort {
                "none" | "off" => 0,
                "low" => 2048,
                "medium" => 8192,
                "high" => 16384,
                "max" | "ultra" => 32768,
                _ => 8192,
            }
        } else {
            let claude_budget = match effort {
                "none" | "off" => 0,
                "minimal" | "low" => 1024,
                "medium" => 4096,
                "high" => 8192,
                "xhigh" | "max" | "ultra" => 16384,
                _ => 4096,
            };
            if claude_budget > 0 {
                if max_tokens <= claude_budget {
                    if max_tokens > 1024 {
                        max_tokens = claude_budget + 4096;
                        claude_budget
                    } else {
                        0
                    }
                } else {
                    claude_budget
                }
            } else {
                0
            }
        };
        if budget > 0 {
            let budget = if is_gemini {
                budget
            } else {
                budget.min(max_tokens.saturating_sub(1))
            };
            generation_config.insert(
                "thinkingConfig".to_owned(),
                json!({
                    "includeThoughts": true,
                    "thinkingBudget": budget
                }),
            );
        }
    }

    generation_config.insert("maxOutputTokens".to_owned(), json!(max_tokens));
    if let Some(format) = body.pointer("/text/format") {
        match format.get("type").and_then(Value::as_str) {
            None | Some("text") => {}
            Some("json_schema") => {
                let schema = format.get("schema").ok_or_else(|| {
                    GatewayError::BadRequest("text.format json_schema missing schema".to_owned())
                })?;
                generation_config.insert("responseMimeType".to_owned(), json!("application/json"));
                generation_config.insert("responseJsonSchema".to_owned(), schema.clone());
            }
            Some(other) => {
                return Err(GatewayError::BadRequest(format!(
                    "unsupported text format for Gemini upstream: {other}"
                )));
            }
        }
    }

    Ok((!generation_config.is_empty()).then_some(Value::Object(generation_config)))
}

// Gemini ingress represents a nullable field as a JSON Schema union. Recover
// its concrete schema before the Gemini keyword filter removes anyOf. Only
// annotations may sit beside the union: sibling constraints can exclude null.
fn restore_nullable_parameter(obj: &mut serde_json::Map<String, Value>) {
    if !obj.contains_key("anyOf")
        || obj.keys().any(|key| {
            !matches!(
                key.as_str(),
                "anyOf" | "description" | "title" | "default" | "examples" | "$comment"
            )
        })
    {
        return;
    }
    let Some([first, second]) = obj
        .get_mut("anyOf")
        .and_then(Value::as_array_mut)
        .map(Vec::as_mut_slice)
    else {
        return;
    };
    let null_only = |branch: &Value| {
        branch["type"] == "null" && branch.as_object().is_some_and(|fields| fields.len() == 1)
    };
    let typed = if null_only(first) {
        second
    } else if null_only(second) {
        first
    } else {
        return;
    };
    if !matches!(
        typed["type"].as_str(),
        Some("string" | "integer" | "number" | "boolean" | "object" | "array")
    ) {
        return;
    }
    if let Some(fields) = typed.as_object_mut() {
        let mut restored = std::mem::take(fields);
        restored.insert("nullable".to_owned(), Value::Bool(true));
        if let Some(description) = obj.remove("description") {
            restored.insert("description".to_owned(), description);
        }
        *obj = restored;
    }
}

pub(crate) fn sanitize_gemini_schema(schema: &mut Value) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };
    restore_nullable_parameter(obj);
    const ALLOWED_KEYS: &[&str] = &[
        "type",
        "format",
        "description",
        "nullable",
        "enum",
        "properties",
        "required",
        "items",
    ];
    // Do not mistake tuple or containment constraints for an unconstrained
    // element schema when filtering unsupported JSON Schema keywords.
    let free_items = obj
        .get("items")
        .is_none_or(|items| items.as_bool() == Some(true))
        && obj.keys().all(|key| {
            matches!(
                key.as_str(),
                "type"
                    | "items"
                    | "title"
                    | "description"
                    | "nullable"
                    | "default"
                    | "examples"
                    | "$comment"
            )
        });
    obj.retain(|k, _| ALLOWED_KEYS.contains(&k.as_str()));

    if let Some(types) = obj.get("type").and_then(Value::as_array) {
        let is_nullable = types.iter().any(|t| t.as_str() == Some("null"));
        match types
            .iter()
            .find_map(|t| t.as_str().filter(|&s| s != "null"))
        {
            Some(main_type) => {
                obj.insert("type".to_owned(), json!(main_type));
            }
            None => {
                obj.insert("type".to_owned(), json!("string"));
            }
        }
        if is_nullable {
            obj.insert("nullable".to_owned(), json!(true));
        }
    }

    if obj.get("type").and_then(Value::as_str) != Some("string") {
        obj.remove("enum");
    } else if let Some(enums) = obj.get_mut("enum").and_then(Value::as_array_mut) {
        for val in enums.iter_mut() {
            if !val.is_string() {
                let s = match &*val {
                    Value::Bool(b) => b.to_string(),
                    Value::Number(n) => n.to_string(),
                    other => other.to_string(),
                };
                *val = Value::String(s);
            }
        }
    }

    if let Some(req) = obj.get_mut("required") {
        if let Some(arr) = req.as_array_mut() {
            arr.retain(Value::is_string);
            if arr.is_empty() {
                obj.remove("required");
            }
        } else {
            obj.remove("required");
        }
    }

    if let Some(properties) = obj.get_mut("properties").and_then(Value::as_object_mut) {
        for prop in properties.values_mut() {
            sanitize_gemini_schema(prop);
        }
    }
    if free_items && obj.get("type").and_then(Value::as_str) == Some("array") {
        // Gemini requires an items schema. An empty one keeps arbitrary
        // element values legal, as in the client's untyped batch.
        obj.insert("items".to_owned(), json!({}));
    } else if let Some(items) = obj.get_mut("items") {
        sanitize_gemini_schema(items);
    }
}

fn push_part(contents: &mut Vec<Value>, role: &str, part: Value) {
    if let Some(last) = contents.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(parts) = last.get_mut("parts").and_then(Value::as_array_mut)
    {
        parts.push(part);
        return;
    }
    contents.push(json!({
        "role": role,
        "parts": [part]
    }));
}

fn system_prompt_parts(item: &Value) -> Result<Vec<Value>, GatewayError> {
    match item.get("content") {
        Some(Value::String(text)) => Ok(vec![json!({"text": text})]),
        Some(Value::Array(parts)) => {
            let mut texts = Vec::with_capacity(parts.len());
            for part in parts {
                let part_type = part.get("type").and_then(Value::as_str).unwrap_or("text");
                if !matches!(part_type, "input_text" | "output_text" | "text") {
                    return Err(GatewayError::BadRequest(format!(
                        "unsupported system content part type: {part_type}"
                    )));
                }
                let text = part.get("text").and_then(Value::as_str).ok_or_else(|| {
                    GatewayError::BadRequest("system content part missing text".to_owned())
                })?;
                texts.push(json!({"text": text}));
            }
            Ok(texts)
        }
        _ => Err(GatewayError::BadRequest(
            "system content must be a string or array".to_owned(),
        )),
    }
}

/// True for the message items that carry prompt text instead of conversation
/// turns: an untyped or `message` item whose role is `developer` or `system`.
fn is_system_message(item: &Value) -> bool {
    let is_message = item
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(|item_type| item_type == "message");
    is_message
        && matches!(
            item.get("role").and_then(Value::as_str),
            Some("developer" | "system")
        )
}

fn append_gemini_input_item(
    item: &Value,
    contents: &mut Vec<Value>,
    system_parts: &mut Vec<Value>,
    call_to_tool_name: &std::collections::HashMap<String, String>,
    is_gemini: bool,
    leading_system: bool,
    gemini_ingress: bool,
) -> Result<(), GatewayError> {
    let item_type = item
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| {
            (item.get("role").and_then(Value::as_str).is_some() && item.get("content").is_some())
                .then_some("message")
        })
        .ok_or_else(|| GatewayError::BadRequest("input item missing type".to_owned()))?;

    match item_type {
        "message" => {
            let role = item
                .get("role")
                .and_then(Value::as_str)
                .ok_or_else(|| GatewayError::BadRequest("message item missing role".to_owned()))?;
            match role {
                // Only the leading run of developer messages is a system prompt.
                // Codex appends one later in the history every turn, such as
                // `<workspace_context>`, and the gateway appends its own context
                // notes; lifting those into `systemInstruction` would prepend new
                // bytes ahead of the whole transcript and drop the provider's
                // prefix cache on every single turn. They also belong at the point
                // in time they describe, not at the top.
                "developer" | "system" => {
                    let parts = system_prompt_parts(item)?;
                    if leading_system {
                        system_parts.extend(parts);
                    } else {
                        for part in parts {
                            // Same rule as the user and assistant text above:
                            // an empty text part is still a new byte range on
                            // the wire, so it never rides with the messages.
                            if part
                                .get("text")
                                .and_then(Value::as_str)
                                .is_none_or(str::is_empty)
                            {
                                continue;
                            }
                            push_part(contents, "user", part);
                        }
                    }
                }
                "user" => {
                    append_gemini_content(item.get("content"), contents, "user")?;
                }
                "assistant" => {
                    append_gemini_content(item.get("content"), contents, "model")?;
                }
                other => {
                    return Err(GatewayError::BadRequest(format!(
                        "unsupported message role: {other}"
                    )));
                }
            }
        }
        "function_call" => {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| GatewayError::BadRequest("function_call missing name".to_owned()))?;
            let upstream_name = item.get("namespace").and_then(Value::as_str).map_or_else(
                || name.to_owned(),
                |namespace| format!("{namespace}__{name}"),
            );
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    GatewayError::BadRequest("function_call missing call_id".to_owned())
                })?;
            let clean_call_id = call_id
                .split_once("_ts_")
                .map_or(call_id, |(clean, _)| clean);
            let arguments = match item.get("arguments") {
                Some(Value::String(s)) => {
                    serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                }
                Some(Value::Object(obj)) => Value::Object(obj.clone()),
                _ => json!({}),
            };
            let mut part = json!({
                "functionCall": {
                    "id": clean_call_id,
                    "name": sanitize_tool_name(&upstream_name),
                    "args": arguments
                }
            });
            let sig = extract_thought_signature(item, is_gemini);
            if is_gemini || sig != SKIP_THOUGHT_SIGNATURE_VALIDATOR {
                part["thoughtSignature"] = json!(sig);
            }
            push_part(contents, "model", part);
        }
        "function_call_output" | "custom_tool_call_output" => {
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    GatewayError::BadRequest("function_call_output missing call_id".to_owned())
                })?;
            let clean_call_id = call_id
                .split_once("_ts_")
                .map_or(call_id, |(clean, _)| clean);
            let tool_name = call_to_tool_name
                .get(call_id)
                .or_else(|| call_to_tool_name.get(clean_call_id))
                .cloned()
                .unwrap_or_else(|| sanitize_tool_name(clean_call_id));
            let mut part = json!({"functionResponse":{"id": clean_call_id, "name": tool_name}});
            let response = &mut part["functionResponse"];
            // A screenshot becomes an input_text marker on replay. Keep the
            // same text rendering, without interpreting arbitrary JSON arrays
            // or native Gemini attachment labels as Chat tool output.
            if let Some(parts) = item.get("output").and_then(Value::as_array)
                && (parts.iter().any(|p| p["type"] == "input_image")
                    || (!gemini_ingress
                        && !parts.is_empty()
                        && parts.iter().all(|p| p["type"] == "input_text")))
            {
                attach_tool_parts(response, parts, gemini_ingress)?;
            } else {
                let output = match item.get("output") {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => serde_json::to_string(other)?,
                    None => String::new(),
                };
                response["response"] = json!({"output": output});
            }
            push_part(contents, "user", part);
        }
        "custom_tool_call" => {
            let name = item.get("name").and_then(Value::as_str).ok_or_else(|| {
                GatewayError::BadRequest("custom_tool_call missing name".to_owned())
            })?;
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    GatewayError::BadRequest("custom_tool_call missing call_id".to_owned())
                })?;
            let clean_call_id = call_id
                .split_once("_ts_")
                .map_or(call_id, |(clean, _)| clean);
            let input = item.get("input").and_then(Value::as_str).unwrap_or("");
            let sig = extract_thought_signature(item, is_gemini);
            let mut part = json!({
                "functionCall": {
                    "id": clean_call_id,
                    "name": sanitize_tool_name(name),
                    "args": { "input": input }
                }
            });
            if is_gemini || sig != SKIP_THOUGHT_SIGNATURE_VALIDATOR {
                part["thoughtSignature"] = json!(sig);
            }
            push_part(contents, "model", part);
        }
        "tool_search_call" => {
            let execution = item
                .get("execution")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    GatewayError::BadRequest("tool_search_call missing execution".to_owned())
                })?;
            if execution == "server" {
                return Ok(());
            }
            if execution != "client" {
                return Err(GatewayError::BadRequest(format!(
                    "unsupported tool_search_call execution: {execution}"
                )));
            }
            let call_id = item.get("call_id").and_then(Value::as_str).ok_or_else(|| {
                GatewayError::BadRequest("tool_search_call missing call_id".to_owned())
            })?;
            let clean_call_id = call_id
                .split_once("_ts_")
                .map_or(call_id, |(clean, _)| clean);
            let arguments = item
                .get("arguments")
                .filter(|arguments| arguments.is_object())
                .ok_or_else(|| {
                    GatewayError::BadRequest(
                        "tool_search_call arguments must be an object".to_owned(),
                    )
                })?;
            let mut part = json!({
                "functionCall": {
                    "id": clean_call_id,
                    "name": "tool_search",
                    "args": arguments
                }
            });
            let sig = extract_thought_signature(item, is_gemini);
            if is_gemini || sig != SKIP_THOUGHT_SIGNATURE_VALIDATOR {
                part["thoughtSignature"] = json!(sig);
            }
            push_part(contents, "model", part);
        }
        "tool_search_output" => {
            let execution = item
                .get("execution")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    GatewayError::BadRequest("tool_search_output missing execution".to_owned())
                })?;
            if execution == "server" {
                return Ok(());
            }
            if execution != "client" {
                return Err(GatewayError::BadRequest(format!(
                    "unsupported tool_search_output execution: {execution}"
                )));
            }
            let call_id = item.get("call_id").and_then(Value::as_str).ok_or_else(|| {
                GatewayError::BadRequest("tool_search_output missing call_id".to_owned())
            })?;
            let clean_call_id = call_id
                .split_once("_ts_")
                .map_or(call_id, |(clean, _)| clean);
            let tools = item.get("tools").and_then(Value::as_array).ok_or_else(|| {
                GatewayError::BadRequest("tool_search_output missing tools".to_owned())
            })?;
            let output_str = serde_json::to_string(tools)?;
            push_part(
                contents,
                "user",
                json!({
                    "functionResponse": {
                        "id": clean_call_id,
                        "name": "tool_search",
                        "response": {
                            "output": output_str
                        }
                    }
                }),
            );
        }
        "agent_message" => {
            let text = crate::protocol::convert::agent_message_text(item)?;
            push_part(contents, "user", json!({"text": text}));
        }
        "compaction" => {
            // A compaction summary does belong in the system block: it replaces
            // messages that used to sit ahead of the transcript. It is added
            // once per compaction rather than once per turn, so the prefix it
            // moves is paid for at compaction time, not on every request.
            let token = item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !token.is_empty() {
                system_parts.push(json!({"text": format!("[compaction summary: {token}]")}));
            }
        }
        "configuration_update"
        | "compaction_trigger"
        | "reasoning"
        | "web_search_call"
        | "image_generation_call"
        | "additional_tools" => {}
        other => {
            return Err(GatewayError::BadRequest(format!(
                "unsupported input item type: {other}"
            )));
        }
    }
    Ok(())
}

fn inline_image_part(part: &Value) -> Result<Value, GatewayError> {
    let url = part
        .get("image_url")
        .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)))
        .ok_or_else(|| GatewayError::BadRequest("input_image missing image_url".to_owned()))?;
    let (mime, data) = url
        .strip_prefix("data:")
        .ok_or_else(|| {
            GatewayError::BadRequest("Gemini requires an inline base64 image data URL".to_owned())
        })?
        .split_once(";base64,")
        .ok_or_else(|| {
            GatewayError::BadRequest("input_image data URL must be base64".to_owned())
        })?;
    Ok(json!({"inlineData":{"mimeType":mime,"data":data}}))
}

// Inbound Gemini encodes the response object first, then an optional label
// immediately before each image. Only decode this layout for that adapter.
// Use the current image bytes after normalization, never the original payload.
fn attach_tool_parts(
    response: &mut Value,
    parts: &[Value],
    gemini_ingress: bool,
) -> Result<(), GatewayError> {
    let mut images = Vec::new();
    let mut text = Vec::new();
    let mut parts = parts.iter();
    if gemini_ingress {
        response["response"] = parts
            .next()
            .and_then(|part| part["text"].as_str())
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .filter(Value::is_object)
            .ok_or_else(|| {
                GatewayError::BadRequest("invalid Gemini function response".to_owned())
            })?;
    }
    let mut label = None;
    for part in parts {
        match part["type"].as_str() {
            Some("input_image") => {
                let mut image = inline_image_part(part)?;
                if let Some(name) = label.take() {
                    image["inlineData"]["displayName"] = Value::String(name);
                }
                images.push(image);
            }
            Some("input_text" | "output_text" | "text") => {
                let value = part["text"].as_str().ok_or_else(|| {
                    GatewayError::BadRequest("missing tool result text".to_owned())
                })?;
                if gemini_ingress {
                    if label.replace(value.to_owned()).is_some() {
                        return Err(GatewayError::BadRequest(
                            "missing labeled tool image".to_owned(),
                        ));
                    }
                } else {
                    text.push(value);
                }
            }
            _ => {
                return Err(GatewayError::BadRequest(
                    "unsupported tool result part".to_owned(),
                ));
            }
        }
    }
    if label.is_some() {
        return Err(GatewayError::BadRequest(
            "missing labeled tool image".to_owned(),
        ));
    }
    if !gemini_ingress {
        response["response"] = json!({"output": text.join("\n")});
    }
    if !images.is_empty() {
        response["parts"] = Value::Array(images);
    }
    Ok(())
}

fn append_gemini_content(
    content: Option<&Value>,
    contents: &mut Vec<Value>,
    role: &str,
) -> Result<(), GatewayError> {
    match content {
        Some(Value::String(text)) => {
            if !text.is_empty() {
                push_part(contents, role, json!({"text": text}));
            }
            Ok(())
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                let part_type = part.get("type").and_then(Value::as_str).unwrap_or("text");
                match part_type {
                    "input_text" | "output_text" | "text" => {
                        if let Some(text) = part.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            push_part(contents, role, json!({"text": text}));
                        }
                    }
                    "input_image" => push_part(contents, role, inline_image_part(part)?),
                    other => {
                        return Err(GatewayError::BadRequest(format!(
                            "unsupported content part type: {other}"
                        )));
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
