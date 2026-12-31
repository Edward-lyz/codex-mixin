use super::tool_map::ToolNameMap;
use super::*;

/// A Lite declaration is a developer-owned snapshot, not an accumulation of
/// every additional_tools item in replay. A new user turn after assistant/tool
/// activity ends the previous snapshot, unless the client supplies a new one.
pub(crate) fn current_tool_declarations(body: &Value) -> Result<&[Value], GatewayError> {
    let input = body["input"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if let Some(t) = body.get("tools") {
        return t
            .as_array()
            .map(Vec::as_slice)
            .ok_or_else(|| GatewayError::BadRequest("tools must be an array".into()));
    }
    turn_tool_declarations(input)
}

/// Legacy turn-local selection restricted to a live slice (e.g. the suffix
/// following a verified checkpoint). No tools may come from older history.
pub(crate) fn turn_tool_declarations(input: &[Value]) -> Result<&[Value], GatewayError> {
    let mut current = &[][..];
    let mut work_since_snapshot = false;
    for item in input {
        match (item["type"].as_str(), item["role"].as_str()) {
            (Some("additional_tools"), Some("developer")) => {
                current = item["tools"].as_array().map(Vec::as_slice).ok_or_else(|| {
                    GatewayError::BadRequest("additional_tools missing tools".into())
                })?;
                work_since_snapshot = false;
            }
            (Some("message") | None, Some("user")) if work_since_snapshot => current = &[],
            (_, Some("assistant"))
            | (
                Some(
                    "tool_search_call"
                    | "tool_search_output"
                    | "function_call"
                    | "function_call_output"
                    | "compaction_trigger",
                ),
                _,
            ) => work_since_snapshot = true,
            _ => {}
        }
    }
    Ok(current)
}

pub(crate) fn collect_active_tools(body: &Value) -> Result<Value, GatewayError> {
    collect_tools(body, true)
}

/// Other protocols cannot forward a Responses allowed_tools object verbatim.
/// Narrow the current turn's active declarations before flattening namespaces
/// or sanitizing names. Native Responses keeps its original declaration list.
pub(crate) fn collect_translated_tools(
    body: &Value,
) -> Result<(Value, Option<&Value>), GatewayError> {
    let mut active = collect_active_tools(body)?;
    let choice = &body["tool_choice"];
    if choice["type"] != "allowed_tools" {
        return Ok((active, None));
    }
    if !matches!(choice["mode"].as_str(), Some("auto" | "required"))
        || choice.as_object().is_none_or(|fields| fields.len() != 3)
    {
        return Err(GatewayError::BadRequest(
            "allowed_tools requires type, tools and mode auto or required".into(),
        ));
    }
    let selectors = choice["tools"]
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or_else(|| {
            GatewayError::BadRequest("allowed_tools requires a nonempty tools array".into())
        })?;
    let mut allowed = HashMap::new();
    for selector in selectors {
        let namespace = selector["namespace"].as_str();
        if selector["type"] != "function"
            || selector["name"]
                .as_str()
                .is_none_or(|name| name.trim().is_empty())
            || namespace.is_some_and(|name| name.trim().is_empty())
            || selector
                .as_object()
                .is_none_or(|fields| fields.len() != 2 + usize::from(namespace.is_some()))
        {
            return Err(GatewayError::BadRequest(
                "allowed_tools translation supports only function names with an optional namespace"
                    .into(),
            ));
        }
        allowed.insert(qualified_tool_key(namespace, selector), false);
    }
    let mut keep = |namespace: Option<&str>, tool: &Value| {
        if tool["type"] != "function" || tool.get("namespace").is_some() {
            return false;
        }
        let Some(found) = allowed.get_mut(&qualified_tool_key(namespace, tool)) else {
            return false;
        };
        *found = true;
        true
    };
    if let Some(tools) = active.as_array_mut() {
        tools.retain_mut(|tool| {
            if tool["type"] != "namespace" {
                return keep(None, tool);
            }
            let Some(name) = tool["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            else {
                return false;
            };
            let Some(children) = tool.get_mut("tools").and_then(Value::as_array_mut) else {
                return false;
            };
            children.retain(|child| keep(Some(&name), child));
            !children.is_empty()
        });
    }
    if allowed.values().any(|found| !found) {
        return Err(GatewayError::BadRequest(
            "allowed_tools must reference active function declarations".into(),
        ));
    }
    Ok((active, Some(&choice["mode"])))
}

/// The client's declared tools without the results of its client-side
/// tool_search. Gemini needs a declaration for every callable function, but
/// adding a search result to the declaration list would change the cached
/// prompt prefix; the stable dispatcher carries those calls instead.
pub(crate) fn collect_declared_tools(body: &Value) -> Result<Value, GatewayError> {
    collect_tools(body, false)
}

fn collect_tools(body: &Value, include_discovered: bool) -> Result<Value, GatewayError> {
    let input = body["input"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let declared = current_tool_declarations(body)?;
    if body["tool_choice"] == "none" {
        return Ok(Value::Array(Vec::new()));
    }
    let mut tools = declared.to_vec();
    let search = declared
        .iter()
        .any(|t| t["type"] == "tool_search" && t["execution"] == "client");
    // Only explicit deferred entries declare a closed directory. Codex can
    // offer pinned, direct MCP tools and hide other tools until this turn's
    // matched search returns them; an ordinary namespace is not an inventory.
    let closed = declared.iter().any(|t| {
        t["defer_loading"] == true
            || (t["type"] == "namespace"
                && t["tools"]
                    .as_array()
                    .is_some_and(|ts| ts.iter().any(|x| x["defer_loading"] == true)))
    });
    let mut found = HashSet::new();
    let mut pending = HashSet::new();
    // Without a directory the client can supply a new definition in its
    // reply to this turn's call. Do not carry such a grant into a new user turn.
    let start = if closed {
        0
    } else {
        input
            .iter()
            .rposition(|i| i["role"] == "user")
            .map_or(0, |i| i + 1)
    };
    if search && include_discovered {
        for item in &input[start..] {
            if item["execution"] != "client" {
                continue;
            }
            let Some(id) = item["call_id"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            if item["type"] == "tool_search_call" && item["arguments"].is_object() {
                pending.insert(id);
                continue;
            }
            if item["type"] != "tool_search_output"
                || !pending.remove(id)
                || item["status"].as_str().is_some_and(|s| s != "completed")
            {
                continue;
            }
            let discovered = item["tools"].as_array().ok_or_else(|| {
                GatewayError::BadRequest("tool_search_output missing tools".into())
            })?;
            for tool in discovered {
                if tool["type"] == "namespace" {
                    let (Some(ns), Some(children)) =
                        (tool["name"].as_str(), tool["tools"].as_array())
                    else {
                        continue;
                    };
                    for sub in children {
                        if matches!(sub["type"].as_str(), Some("function" | "custom"))
                            && sub["name"].is_string()
                            && found.insert(qualified_tool_key(Some(ns), sub))
                            && !closed
                        {
                            if let Some(t) = tools
                                .iter_mut()
                                .find(|t| t["type"] == "namespace" && t["name"] == ns)
                            {
                                if let Some(children) = t["tools"].as_array_mut()
                                    && !children
                                        .iter()
                                        .any(|current| tool_key(current) == tool_key(sub))
                                {
                                    children.push(sub.clone());
                                }
                            } else {
                                let mut namespace = tool.clone();
                                namespace["tools"] = json!([sub]);
                                tools.push(namespace);
                            }
                        }
                    }
                } else if matches!(tool["type"].as_str(), Some("function" | "custom"))
                    && tool["name"].is_string()
                    && found.insert(qualified_tool_key(None, tool))
                    && !closed
                    && !declared.iter().any(|t| tool_key(t) == tool_key(tool))
                {
                    tools.push(tool.clone());
                }
            }
        }
    }
    tools.retain_mut(|tool| {
        let deferred = tool["defer_loading"] == true;
        if tool["type"] == "namespace" {
            let ns = tool["name"].as_str().map(str::to_owned);
            if let Some(nested) = tool.get_mut("tools").and_then(Value::as_array_mut) {
                nested.retain_mut(|sub| {
                    let keep = (!deferred && sub["defer_loading"] != true)
                        || found.contains(&qualified_tool_key(ns.as_deref(), sub));
                    if keep && let Some(obj) = sub.as_object_mut() {
                        obj.remove("defer_loading");
                    }
                    keep
                });
                if nested.is_empty() {
                    return false;
                }
            }
        } else if deferred && !found.contains(&qualified_tool_key(None, tool)) {
            return false;
        }
        if let Some(obj) = tool.as_object_mut() {
            obj.remove("defer_loading");
        }
        true
    });
    Ok(Value::Array(tools))
}

fn qualified_tool_key(namespace: Option<&str>, tool: &Value) -> (String, String) {
    (namespace.unwrap_or_default().to_owned(), tool_key(tool))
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
    {
        // Never decide integrality from rounded f64: 8.0000000000000001
        // parses to the same float as 8.0. Only rewrite a provable .0 token.
        #[derive(serde::Deserialize)]
        struct RawLimit<'a> {
            #[serde(borrow)]
            limit: &'a serde_json::value::RawValue,
        }
        if let Ok(parsed) = serde_json::from_str::<RawLimit>(raw)
            && let Some((digits, zeros)) = parsed.limit.get().split_once('.')
            && !zeros.is_empty()
            && zeros.bytes().all(|b| b == b'0')
            && let Ok(value) = digits.parse::<u64>()
            && value <= 9_007_199_254_740_991
        {
            *limit = Value::from(value);
        }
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
    selected_function: Option<&str>,
) -> Option<Value> {
    let mut choice = match value {
        Some(Value::String(choice)) if choice == "auto" => Some(json!({"type": "auto"})),
        Some(Value::String(choice)) if choice == "required" || choice == "any" => {
            Some(json!({"type": "any"}))
        }
        Some(Value::String(choice)) if choice == "none" => Some(json!({"type": "none"})),
        _ => selected_function.map(|name| json!({"type":"tool", "name":name})),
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
