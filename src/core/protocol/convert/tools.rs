use super::tool_map::ToolNameMap;
use super::*;

pub(crate) fn collect_active_tools(body: &Value) -> Result<Value, GatewayError> {
    let mut active_tools = match body.get("tools") {
        Some(Value::Array(tools)) => tools.clone(),
        Some(_) => {
            return Err(GatewayError::BadRequest(
                "tools must be an array".to_owned(),
            ));
        }
        None => Vec::new(),
    };
    let mut exact_tools = HashSet::new();
    let mut namespace_indexes = HashMap::new();
    let mut namespace_tool_indexes = HashMap::<String, HashMap<String, usize>>::new();
    for (index, tool) in active_tools.iter().enumerate() {
        if tool.get("type").and_then(Value::as_str) == Some("namespace")
            && let Some(namespace) = tool.get("name").and_then(Value::as_str)
        {
            namespace_indexes
                .entry(namespace.to_owned())
                .or_insert(index);
            let nested_indexes = namespace_tool_indexes
                .entry(namespace.to_owned())
                .or_default();
            if let Some(nested_tools) = tool.get("tools").and_then(Value::as_array) {
                for (nested_index, nested) in nested_tools.iter().enumerate() {
                    if let Some(name) = nested.get("name").and_then(Value::as_str) {
                        nested_indexes
                            .entry(name.to_owned())
                            .or_insert(nested_index);
                    }
                }
            }
        } else {
            exact_tools.insert(tool_key(tool));
        }
    }
    let Some(Value::Array(input)) = body.get("input") else {
        return Ok(Value::Array(active_tools));
    };
    // A retained search result is history, not a fresh grant. A standard
    // Responses turn offers its client search; Lite may instead offer its
    // current tools in a developer additional_tools item without a tools field.
    let grant_search_results = body.get("tool_choice").and_then(Value::as_str) != Some("none")
        && (active_tools
            .iter()
            .any(|t| t["type"] == "tool_search" && t["execution"] == "client")
            || (body.get("tools").is_none()
                && input.iter().any(|i| {
                    i["type"] == "additional_tools"
                        && i["role"] == "developer"
                        && i.get("tools")
                            .and_then(Value::as_array)
                            .is_some_and(|t| !t.is_empty())
                })));
    for item in input {
        let item_type = item.get("type").and_then(Value::as_str);
        let discovered_tools = match item_type {
            Some("tool_search_output")
                if grant_search_results
                    && item.get("execution").and_then(Value::as_str) == Some("client") =>
            {
                item.get("tools").and_then(Value::as_array).ok_or_else(|| {
                    GatewayError::BadRequest("tool_search_output missing tools".to_owned())
                })?
            }
            Some("additional_tools") => {
                item.get("tools").and_then(Value::as_array).ok_or_else(|| {
                    GatewayError::BadRequest("additional_tools missing tools".to_owned())
                })?
            }
            _ => continue,
        };
        // Codex retains every tool search result, and overlapping searches can
        // return the same definition again in later turns.
        for tool in discovered_tools {
            if tool.get("type").and_then(Value::as_str) == Some("namespace") {
                let namespace = tool.get("name").and_then(Value::as_str).ok_or_else(|| {
                    GatewayError::BadRequest("namespace tool missing name".to_owned())
                })?;
                if let Some(&existing_index) = namespace_indexes.get(namespace) {
                    let discovered_nested =
                        tool.get("tools").and_then(Value::as_array).ok_or_else(|| {
                            GatewayError::BadRequest("namespace tool missing tools".to_owned())
                        })?;
                    let nested_indexes = namespace_tool_indexes
                        .entry(namespace.to_owned())
                        .or_default();
                    let existing_nested = active_tools[existing_index]
                        .get_mut("tools")
                        .and_then(Value::as_array_mut)
                        .ok_or_else(|| {
                            GatewayError::BadRequest("namespace tool missing tools".to_owned())
                        })?;
                    for nested in discovered_nested {
                        let nested_name =
                            nested.get("name").and_then(Value::as_str).ok_or_else(|| {
                                GatewayError::BadRequest(
                                    "namespace function tool missing name".to_owned(),
                                )
                            })?;
                        if !nested_indexes.contains_key(nested_name) {
                            nested_indexes.insert(nested_name.to_owned(), existing_nested.len());
                            existing_nested.push(nested.clone());
                        }
                    }
                    continue;
                }
                namespace_indexes.insert(namespace.to_owned(), active_tools.len());
                let nested_indexes = namespace_tool_indexes
                    .entry(namespace.to_owned())
                    .or_default();
                if let Some(nested_tools) = tool.get("tools").and_then(Value::as_array) {
                    for (nested_index, nested) in nested_tools.iter().enumerate() {
                        if let Some(name) = nested.get("name").and_then(Value::as_str) {
                            nested_indexes
                                .entry(name.to_owned())
                                .or_insert(nested_index);
                        }
                    }
                }
                active_tools.push(tool.clone());
                continue;
            }
            if exact_tools.insert(tool_key(tool)) {
                active_tools.push(tool.clone());
            }
        }
    }
    Ok(Value::Array(active_tools))
}

fn tool_key(tool: &Value) -> String {
    match (tool["type"].as_str(), tool["name"].as_str()) {
        (Some(kind), Some(name)) => format!("{kind}:{name}"),
        _ => tool.to_string(),
    }
}

/// Codex decodes an integer search limit, although its schema permits JSON
/// numbers. Only rewrite exactly representable whole-number limits; preserve
/// all other arguments rather than rounding a model's request.
pub(crate) fn client_search_arguments(raw: &str) -> Result<Value, String> {
    let mut args: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let fields = args
        .as_object_mut()
        .ok_or_else(|| "tool search arguments must be an object".to_owned())?;
    if let Some(limit) = fields.get_mut("limit")
        && limit.is_f64()
        && let Some(value) = limit.as_f64()
        && (0.0..=9_007_199_254_740_991.0).contains(&value)
        && value.fract() == 0.0
    {
        *limit = Value::from(value as u64);
    }
    Ok(args)
}

/// Anthropic hosted web search settings; `None` at call sites means disabled.
#[derive(Clone, Copy)]
pub(crate) struct WebSearchTool<'a> {
    pub(crate) tool_type: &'a str,
    pub(crate) max_uses: Option<u64>,
}

pub(super) fn convert_tools(
    tools: Option<&Value>,
    web_search: Option<WebSearchTool<'_>>,
    use_mcp_bridge_names: bool,
) -> Result<(Vec<Tool>, ToolNameMap), GatewayError> {
    let mut result = Vec::new();
    let mut names = ToolNameMap::default();
    let Some(Value::Array(tools)) = tools else {
        return Ok((result, names));
    };
    let mut web_search_added = false;
    for tool in tools {
        if is_codex_web_search_function(tool) {
            add_web_search_tool(tool, web_search, &mut web_search_added, &mut result)?;
            continue;
        }
        match tool.get("type").and_then(Value::as_str) {
            Some("function") => {
                add_function_tool(tool, use_mcp_bridge_names, &mut result, &mut names)?
            }
            Some("namespace") => {
                add_namespace_tool(tool, use_mcp_bridge_names, &mut result, &mut names)?
            }
            Some("custom") => add_custom_tool(tool, use_mcp_bridge_names, &mut result, &mut names)?,
            Some("tool_search") => {
                add_tool_search(tool, use_mcp_bridge_names, &mut result, &mut names)?
            }
            Some("web_search" | "web_search_preview") => {
                add_web_search_tool(tool, web_search, &mut web_search_added, &mut result)?
            }
            Some("image_generation") => {
                tracing::debug!("omitting legacy OpenAI-hosted image_generation tool")
            }
            Some(other) => {
                return Err(GatewayError::BadRequest(format!(
                    "unsupported tool type: {other}"
                )));
            }
            None => {
                return Err(GatewayError::BadRequest(
                    "tool definition missing type".to_owned(),
                ));
            }
        }
    }
    Ok((result, names))
}

fn add_web_search_tool(
    tool: &Value,
    web_search: Option<WebSearchTool<'_>>,
    added: &mut bool,
    result: &mut Vec<Tool>,
) -> Result<(), GatewayError> {
    let Some(web_search) = web_search else {
        tracing::debug!("omitting unavailable hosted web_search tool");
        return Ok(());
    };
    if !*added && let Some(server_tool) = web_search_server_tool(web_search, tool)? {
        result.push(server_tool);
        *added = true;
    }
    Ok(())
}

fn add_function_tool(
    tool: &Value,
    use_mcp_bridge_names: bool,
    result: &mut Vec<Tool>,
    names: &mut ToolNameMap,
) -> Result<(), GatewayError> {
    let (converted, codex_name) = convert_function_tool(tool, None, use_mcp_bridge_names)?;
    let anthropic_name = converted
        .get("name")
        .and_then(Value::as_str)
        .expect("converted function tool missing name")
        .to_owned();
    names.insert(anthropic_name, codex_name)?;
    result.push(converted);
    Ok(())
}

fn add_namespace_tool(
    tool: &Value,
    use_mcp_bridge_names: bool,
    result: &mut Vec<Tool>,
    names: &mut ToolNameMap,
) -> Result<(), GatewayError> {
    let namespace = tool
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("namespace tool missing name".to_owned()))?;
    let nested_tools = tool
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| GatewayError::BadRequest("namespace tool missing tools".to_owned()))?;
    for nested in nested_tools {
        let (converted, codex_name) =
            convert_function_tool(nested, Some(namespace), use_mcp_bridge_names)?;
        let anthropic_name = converted
            .get("name")
            .and_then(Value::as_str)
            .expect("converted namespace tool missing name")
            .to_owned();
        names.insert_namespaced(anthropic_name, namespace.to_owned(), codex_name)?;
        result.push(converted);
    }
    Ok(())
}

fn add_custom_tool(
    tool: &Value,
    use_mcp_bridge_names: bool,
    result: &mut Vec<Tool>,
    names: &mut ToolNameMap,
) -> Result<(), GatewayError> {
    let (converted, codex_name) = convert_custom_tool(tool, use_mcp_bridge_names)?;
    let upstream_name = converted
        .get("name")
        .and_then(Value::as_str)
        .expect("converted custom tool missing name")
        .to_owned();
    names.insert_custom(upstream_name, codex_name)?;
    result.push(converted);
    Ok(())
}

fn add_tool_search(
    tool: &Value,
    use_mcp_bridge_names: bool,
    result: &mut Vec<Tool>,
    names: &mut ToolNameMap,
) -> Result<(), GatewayError> {
    let execution = tool
        .get("execution")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("tool_search missing execution".to_owned()))?
        .to_owned();
    if execution != "client" {
        return Err(GatewayError::BadRequest(format!(
            "unsupported tool_search execution: {execution}"
        )));
    }
    let mut function_tool = tool.clone();
    function_tool["name"] = json!("tool_search");
    let (converted, codex_name) =
        convert_function_tool(&function_tool, None, use_mcp_bridge_names)?;
    let upstream_name = converted
        .get("name")
        .and_then(Value::as_str)
        .expect("converted tool_search missing name")
        .to_owned();
    names.insert_tool_search(upstream_name, codex_name, execution)?;
    result.push(converted);
    Ok(())
}

pub(super) fn is_codex_web_search_function(tool: &Value) -> bool {
    matches!(
        tool.get("name").and_then(Value::as_str),
        Some("web_search" | "web_search_preview")
    )
}

pub(super) fn web_search_server_tool(
    web_search: WebSearchTool<'_>,
    codex_tool: &Value,
) -> Result<Option<Tool>, GatewayError> {
    if codex_tool
        .get("external_web_access")
        .and_then(Value::as_bool)
        == Some(false)
    {
        return Ok(None);
    }
    if codex_tool
        .get("indexed_web_access")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Err(GatewayError::BadRequest(
            "Anthropic web_search cannot preserve Codex indexed-search semantics".to_owned(),
        ));
    }
    if codex_tool.get("search_context_size").is_some() {
        return Err(GatewayError::BadRequest(
            "Anthropic web_search has no equivalent for Codex search_context_size".to_owned(),
        ));
    }
    if let Some(content_types) = codex_tool.get("search_content_types") {
        let content_types = content_types.as_array().ok_or_else(|| {
            GatewayError::BadRequest("web_search search_content_types must be an array".to_owned())
        })?;
        if content_types
            .iter()
            .any(|content_type| content_type.as_str() != Some("text"))
        {
            return Err(GatewayError::BadRequest(
                "Anthropic web_search cannot preserve non-text Codex search content types"
                    .to_owned(),
            ));
        }
    }

    let mut web_search_tool = json!({"type": web_search.tool_type, "name": "web_search"});
    if let Some(max_uses) = web_search.max_uses {
        web_search_tool["max_uses"] = json!(max_uses);
    }
    if let Some(filters) = codex_tool.get("filters") {
        let filters = filters.as_object().ok_or_else(|| {
            GatewayError::BadRequest("web_search filters must be an object".to_owned())
        })?;
        if let Some(allowed_domains) = filters.get("allowed_domains") {
            let allowed_domains = allowed_domains.as_array().ok_or_else(|| {
                GatewayError::BadRequest(
                    "web_search filters.allowed_domains must be an array".to_owned(),
                )
            })?;
            if allowed_domains.iter().any(|domain| !domain.is_string()) {
                return Err(GatewayError::BadRequest(
                    "web_search filters.allowed_domains must contain only strings".to_owned(),
                ));
            }
            web_search_tool["allowed_domains"] = Value::Array(allowed_domains.clone());
        }
    }
    if let Some(user_location) = codex_tool.get("user_location") {
        if !user_location.is_object() {
            return Err(GatewayError::BadRequest(
                "web_search user_location must be an object".to_owned(),
            ));
        }
        web_search_tool["user_location"] = user_location.clone();
    }
    Ok(Some(web_search_tool))
}

pub(super) fn convert_function_tool(
    tool: &Value,
    namespace: Option<&str>,
    use_mcp_bridge_names: bool,
) -> Result<(Tool, String), GatewayError> {
    let name = tool
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("function tool missing name".to_owned()))?;
    let codex_name = name.to_owned();
    let anthropic_name = namespace.map_or_else(
        || upstream_client_tool_name(name, use_mcp_bridge_names),
        |namespace| {
            upstream_client_tool_name(&format!("{namespace}__{name}"), use_mcp_bridge_names)
        },
    );
    let description = tool
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| namespace.map(|namespace| format!("Tool {name} in namespace {namespace}.")));
    let mut input_schema = tool
        .get("parameters")
        .filter(|schema| !schema.is_null())
        .or_else(|| tool.get("input_schema"))
        .filter(|schema| !schema.is_null())
        .or_else(|| tool.get("inputSchema"))
        .filter(|schema| !schema.is_null())
        .cloned()
        .map(reshape_anthropic_input_schema)
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    super::collaboration::prepare_schema(&mut input_schema, namespace, name);
    // Anthropic Messages tools carry only name/description/input_schema.
    // The OpenAI "strict" flag is dropped: anthropic.com ignores unknown
    // fields but Bedrock's Anthropic layer rejects them with 400.
    let converted = match description {
        Some(description) => json!({
            "name": anthropic_name,
            "description": description,
            "input_schema": input_schema
        }),
        None => json!({
            "name": anthropic_name,
            "input_schema": input_schema
        }),
    };
    Ok((converted, codex_name))
}

const ROOT_SCHEMA_COMBINATORS: [&str; 3] = ["oneOf", "anyOf", "allOf"];

#[derive(Clone, Copy)]
enum PropertyConstraint {
    Conjunctive,
    OneOf,
    AnyOf,
}

#[derive(Default)]
struct PropertyDefinitions {
    conjunctive: Vec<Value>,
    one_of: Vec<Value>,
    any_of: Vec<Value>,
}

#[derive(Default)]
struct RootSchemaProperties {
    order: Vec<String>,
    definitions: HashMap<String, PropertyDefinitions>,
}

impl RootSchemaProperties {
    fn add(&mut self, properties: Option<&Value>, constraint: PropertyConstraint) {
        let Some(properties) = properties.and_then(Value::as_object) else {
            return;
        };
        for (name, schema) in properties {
            let definitions = self.definitions.entry(name.clone()).or_insert_with(|| {
                self.order.push(name.clone());
                PropertyDefinitions::default()
            });
            let bucket = match constraint {
                PropertyConstraint::Conjunctive => &mut definitions.conjunctive,
                PropertyConstraint::OneOf => &mut definitions.one_of,
                PropertyConstraint::AnyOf => &mut definitions.any_of,
            };
            if !bucket.contains(schema) {
                bucket.push(schema.clone());
            }
        }
    }

    fn into_schema(mut self) -> Value {
        let mut properties = serde_json::Map::new();
        for name in self.order {
            let Some(mut definitions) = self.definitions.remove(&name) else {
                continue;
            };
            for alternatives in [&mut definitions.one_of, &mut definitions.any_of] {
                if let Some(alternative) = combine_schemas(alternatives, "anyOf") {
                    definitions.conjunctive.push(alternative);
                }
            }
            if let Some(schema) = combine_schemas(&mut definitions.conjunctive, "allOf") {
                properties.insert(name, schema);
            }
        }
        Value::Object(properties)
    }
}

fn combine_schemas(schemas: &mut Vec<Value>, keyword: &str) -> Option<Value> {
    if schemas.len() == 1 {
        return schemas.pop();
    }
    (!schemas.is_empty()).then(|| json!({keyword: std::mem::take(schemas)}))
}

fn schema_required_names(variants: &[Value], union: bool) -> HashSet<String> {
    let mut requirements = variants.iter().filter_map(Value::as_object).map(|variant| {
        variant
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<HashSet<_>>()
    });
    let Some(mut required) = requirements.next() else {
        return HashSet::new();
    };
    for names in requirements {
        if union {
            required.extend(names);
        } else {
            required.retain(|name| names.contains(name));
        }
    }
    required
}

fn reshape_anthropic_input_schema(schema: Value) -> Value {
    let Value::Object(mut root) = schema else {
        return schema;
    };
    let needs_flattening = ROOT_SCHEMA_COMBINATORS
        .iter()
        .any(|keyword| root.get(*keyword).is_some_and(Value::is_array));
    if !needs_flattening {
        root.entry("type").or_insert_with(|| json!("object"));
        return Value::Object(root);
    }

    // Anthropic rejects combinators only at input_schema's root. Preserve
    // property constraints under nested combinators, where Anthropic accepts
    // them; only mutual exclusion between root alternatives is unavoidably lost.
    let mut properties = RootSchemaProperties::default();
    properties.add(root.get("properties"), PropertyConstraint::Conjunctive);
    let mut required = root
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<HashSet<_>>();
    for (keyword, constraint, union_required) in [
        ("oneOf", PropertyConstraint::OneOf, false),
        ("anyOf", PropertyConstraint::AnyOf, false),
        ("allOf", PropertyConstraint::Conjunctive, true),
    ] {
        let Some(variants) = root.get(keyword).and_then(Value::as_array) else {
            continue;
        };
        required.extend(schema_required_names(variants, union_required));
        for variant in variants {
            properties.add(variant.get("properties"), constraint);
        }
    }

    for keyword in ROOT_SCHEMA_COMBINATORS {
        root.remove(keyword);
    }
    root.insert("type".to_owned(), json!("object"));
    root.insert("properties".to_owned(), properties.into_schema());
    let ordered_required = root["properties"]
        .as_object()
        .into_iter()
        .flat_map(|properties| properties.keys())
        .filter(|name| required.contains(*name))
        .cloned()
        .map(Value::String)
        .collect::<Vec<_>>();
    if ordered_required.is_empty() {
        root.remove("required");
    } else {
        root.insert("required".to_owned(), Value::Array(ordered_required));
    }
    Value::Object(root)
}

pub(super) fn convert_custom_tool(
    tool: &Value,
    use_mcp_bridge_names: bool,
) -> Result<(Tool, String), GatewayError> {
    let name = tool
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("custom tool missing name".to_owned()))?;
    let upstream_name = upstream_client_tool_name(name, use_mcp_bridge_names);
    let description = custom_tool_description(tool)?;
    Ok((
        json!({
            "name": upstream_name,
            "description": description,
            "input_schema": {
                "type": "object",
                "properties": {"input": {"type": "string"}},
                "required": ["input"],
                "additionalProperties": false
            }
        }),
        name.to_owned(),
    ))
}

pub(crate) fn custom_tool_description(tool: &Value) -> Result<String, GatewayError> {
    let mut description = tool
        .get("description")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("custom tool missing description".to_owned()))?
        .to_owned();
    description.push_str(
        "\n\nFor this gateway function call, put the complete freeform payload unchanged in the input string field.",
    );
    if let Some(format) = tool.get("format") {
        let format_type = format.get("type").and_then(Value::as_str).ok_or_else(|| {
            GatewayError::BadRequest("custom tool format missing type".to_owned())
        })?;
        let syntax = format
            .get("syntax")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                GatewayError::BadRequest("custom tool format missing syntax".to_owned())
            })?;
        let definition = format
            .get("definition")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                GatewayError::BadRequest("custom tool format missing definition".to_owned())
            })?;
        description.push_str(&format!(
            "\nThe input must satisfy the {format_type} {syntax} grammar:\n{definition}"
        ));
    }
    Ok(description)
}

pub fn sanitize_tool_name(name: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    if sanitized.is_empty() {
        sanitized.push_str("tool");
    }
    if sanitized.len() <= 64 {
        return sanitized;
    }
    let hash = name
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
    sanitized.truncate(47);
    format!("{sanitized}_{hash:016x}")
}

pub(super) fn upstream_client_tool_name(name: &str, use_mcp_bridge_names: bool) -> String {
    let sanitized = sanitize_tool_name(name);
    if !use_mcp_bridge_names || sanitized.starts_with("mcp__") {
        return sanitized;
    }
    sanitize_tool_name(&format!("mcp__codex__{sanitized}"))
}

pub(super) fn convert_tool_choice(
    value: Option<&Value>,
    parallel_tool_calls: Option<bool>,
) -> Option<Value> {
    let mut choice = match value {
        Some(Value::String(choice)) if choice == "auto" => Some(json!({"type": "auto"})),
        Some(Value::String(choice)) if choice == "required" || choice == "any" => {
            Some(json!({"type": "any"}))
        }
        Some(Value::String(choice)) if choice == "none" => Some(json!({"type": "none"})),
        _ => None,
    };
    if parallel_tool_calls == Some(false)
        && !matches!(
            choice
                .as_ref()
                .and_then(|value| value.get("type"))
                .and_then(Value::as_str),
            Some("none")
        )
    {
        let choice = choice.get_or_insert_with(|| json!({"type":"auto"}));
        choice["disable_parallel_tool_use"] = json!(true);
    }
    choice
}
