//! Client-run tool discovery on a Responses route explicitly known
//! not to understand the native discovery items. No lookup or tool runs here.
use super::{
    GatewayError, HashMap, HashSet, Value, client_search_arguments, collect_active_tools, json,
    sanitize_tool_name,
};

const SEARCH: &str = "mixin_client_tool_search";

#[derive(Default)]
pub(crate) struct ResponsesSearch {
    search_offered: bool,
    original_tools: Option<Value>,
    original_choice: Option<Value>,
    namespaces: HashMap<String, (String, String)>,
    search_items: HashSet<String>,
    pending: HashSet<String>,
}

fn is_client(item: &Value, kind: &str) -> bool {
    item["type"] == kind && item["execution"] == "client"
}

fn flat_name(namespace: &str, name: &str) -> String {
    sanitize_tool_name(&format!("{namespace}__{name}"))
}

fn bad(msg: &str) -> GatewayError {
    GatewayError::BadRequest(msg.to_owned())
}

fn validate_continuation(previous: bool, history: &[Value]) -> Result<(), GatewayError> {
    // A previous_response_id belongs to the upstream and is opaque here.
    // Do not trust a returned schema without its actual client search.
    if previous {
        let mut calls = HashSet::new();
        for item in history {
            if let Some(id) = item["call_id"].as_str().filter(|i| !i.is_empty()) {
                if is_client(item, "tool_search_call") && item["arguments"].is_object() {
                    calls.insert(id);
                }
                if is_client(item, "tool_search_output") && !calls.remove(id) {
                    return Err(bad(
                        "client tool discovery on this route requires full history with the matching tool_search_call, not only previous_response_id",
                    ));
                }
            } else if is_client(item, "tool_search_output") {
                return Err(bad(
                    "client tool discovery needs the matching tool_search_call and call_id in full history",
                ));
            }
        }
    }
    Ok(())
}

impl ResponsesSearch {
    pub(crate) fn prepare(
        body: &Value,
        negotiated: bool,
    ) -> Result<Option<(Value, Self)>, GatewayError> {
        let history = body["input"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        validate_continuation(body["previous_response_id"].is_string(), history)?;
        let window = negotiated && super::lite_window::window_prefix(history);
        let has_history = history
            .iter()
            .any(|i| is_client(i, "tool_search_call") || is_client(i, "tool_search_output"));
        let current_input_catalog = negotiated
            && history
                .iter()
                .any(|item| item["type"] == "additional_tools" && item["role"] == "developer");
        if current_input_catalog
            && !has_history
            && let Some(explicit) = body["tools"].as_array()
            && !explicit.iter().any(|t| is_client(t, "tool_search"))
        {
            // An explicit standard catalog can include deferred/hosted schemas.
            // Do not activate, flatten or filter it merely because the input
            // also carries a recognized Lite window.
            let mut wire = body.clone();
            if let Some(items) = wire["input"].as_array_mut() {
                items.retain(|i| i["type"] != "additional_tools");
            }
            return Ok(Some((
                wire,
                Self {
                    original_tools: body.get("tools").cloned(),
                    original_choice: body.get("tool_choice").cloned(),
                    ..Self::default()
                },
            )));
        }
        if !window
            && !has_history
            && !body["tools"]
                .as_array()
                .is_some_and(|ts| ts.iter().any(|t| is_client(t, "tool_search")))
            && !(body.get("tools").is_none()
                && history
                    .iter()
                    .any(|i| i["type"] == "additional_tools" && i["role"] == "developer"))
        {
            return Ok(None);
        }
        let active = collect_active_tools(body)?;
        if !window
            && !has_history
            && !active
                .as_array()
                .is_some_and(|ts| ts.iter().any(|t| is_client(t, "tool_search")))
            && body["tool_choice"] != "none"
        {
            return Ok(None);
        }
        let mut state = Self {
            original_tools: body.get("tools").cloned(),
            original_choice: body.get("tool_choice").cloned(),
            ..Self::default()
        };
        let mut tools = Vec::new();
        for mut tool in active
            .as_array()
            .expect("collected tools are an array")
            .iter()
            .cloned()
        {
            if is_client(&tool, "tool_search") {
                state.search_offered = true;
                let t = tool.as_object_mut().expect("a typed tool is an object");
                t.remove("execution");
                t.insert("type".into(), json!("function"));
                t.insert("name".into(), json!(SEARCH));
            }
            if tool["type"] == "namespace"
                && let Some(ns) = tool["name"].as_str().filter(|n| n.starts_with("mcp__"))
            {
                let nested = tool["tools"]
                    .as_array()
                    .ok_or_else(|| bad("MCP namespace has no tools"))?;
                for sub in nested {
                    if sub["type"] != "function" {
                        return Err(bad("client discovery bridge expects an MCP function"));
                    }
                    let name = sub["name"]
                        .as_str()
                        .ok_or_else(|| bad("MCP function has no name"))?;
                    let flat = flat_name(ns, name);
                    if state
                        .namespaces
                        .insert(flat.clone(), (ns.to_string(), name.to_string()))
                        .is_some()
                    {
                        return Err(bad("MCP tool names collide after conversion"));
                    }
                    let mut sub = sub.clone();
                    let obj = sub.as_object_mut().expect("a typed tool is an object");
                    obj.remove("defer_loading");
                    obj.insert("name".into(), json!(flat));
                    tools.push(sub);
                }
            } else {
                if let Some(t) = tool.as_object_mut() {
                    t.remove("defer_loading");
                }
                tools.push(tool);
            }
        }
        let mut names = HashSet::new();
        for t in &tools {
            if let Some(n) = t["name"].as_str()
                && !names.insert(n)
            {
                return Err(bad("tool names collide in the client search bridge"));
            }
        }
        // A real function using the reserved wire name must never be retyped.
        if active
            .as_array()
            .expect("tools")
            .iter()
            .any(|t| t["name"] == SEARCH)
        {
            return Err(bad("a tool collides with the client search bridge name"));
        }
        let mut wire = body.clone();
        if body.get("tools").is_some() || !tools.is_empty() {
            wire["tools"] = Value::Array(tools);
        }
        if let Some(choice) = wire.get_mut("tool_choice") {
            state.wire_choice(choice);
        }
        if let Some(items) = wire.get_mut("input").and_then(Value::as_array_mut) {
            items.retain(|i| i["type"] != "additional_tools");
            for item in items {
                state.wire_history(item)?;
            }
        }
        Ok(Some((wire, state)))
    }

    fn wire_choice(&self, choice: &mut Value) {
        if self.search_offered && choice["type"] == "tool_search" {
            *choice = json!({"type":"function","name":SEARCH});
        } else if choice["type"] == "allowed_tools" {
            if let Some(list) = choice.get_mut("tools").and_then(Value::as_array_mut) {
                for t in list {
                    self.wire_choice(t);
                }
            }
        } else if choice["type"] == "function" {
            Self::wire_mcp_name(choice);
        }
    }

    fn wire_mcp_name(item: &mut Value) {
        if let (Some(ns), Some(name)) = (
            item["namespace"]
                .as_str()
                .filter(|n| n.starts_with("mcp__")),
            item["name"].as_str(),
        ) {
            let name = flat_name(ns, name);
            let obj = item.as_object_mut().expect("function is an object");
            obj.remove("namespace");
            obj.insert("name".into(), json!(name));
        }
    }

    fn wire_history(&self, item: &mut Value) -> Result<(), GatewayError> {
        if !is_client(item, "tool_search_call") && !is_client(item, "tool_search_output") {
            if item["type"] == "function_call" {
                Self::wire_mcp_name(item);
            }
            return Ok(());
        }
        let id = item["call_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| bad("client search history has no call_id"))?;
        *item = if item["type"] == "tool_search_call" {
            let args = item["arguments"]
                .as_object()
                .ok_or_else(|| bad("client search history arguments must be an object"))?;
            json!({"type":"function_call","name":SEARCH,"call_id":id,"arguments":serde_json::to_string(args)?})
        } else {
            let ts = item["tools"]
                .as_array()
                .ok_or_else(|| bad("client search history has no tools"))?;
            let mut found = Vec::new();
            for t in ts {
                if t["type"] == "namespace"
                    && let Some(ns) = t["name"].as_str()
                {
                    if let Some(nested) = t["tools"].as_array() {
                        for sub in nested {
                            if let Some(n) = sub["name"].as_str() {
                                found.push(flat_name(ns, n));
                            }
                        }
                    }
                } else if let Some(n) = t["name"].as_str() {
                    found.push(n.to_string());
                }
            }
            json!({"type":"function_call_output","call_id":id,"output":serde_json::to_string(&found)?})
        };
        Ok(())
    }

    /// Keep ordinary function deltas; our client-search arguments are exposed
    /// once, as a complete object. Never announce a truncated call as complete.
    pub(crate) fn restore(&mut self, event: &mut Value) -> Result<bool, String> {
        if matches!(
            event["type"].as_str(),
            Some(
                "response.function_call_arguments.delta" | "response.function_call_arguments.done"
            )
        ) && event["item_id"]
            .as_str()
            .is_some_and(|id| self.search_items.contains(id))
        {
            return Ok(false);
        }
        if let Some(response) = event.get_mut("response").and_then(Value::as_object_mut) {
            for (key, original) in [
                ("tools", &self.original_tools),
                ("tool_choice", &self.original_choice),
            ] {
                if response.contains_key(key) {
                    if let Some(value) = original {
                        response.insert(key.into(), value.clone());
                    } else {
                        response.remove(key);
                    }
                }
            }
        }
        let added = event["type"] == "response.output_item.added";
        if let Some(item) = event.get_mut("item") {
            self.restore_item(item, added)?;
        }
        if let Some(items) = event
            .pointer_mut("/response/output")
            .and_then(Value::as_array_mut)
        {
            for item in items {
                let partial = item["status"] == "in_progress" || item["status"] == "incomplete";
                self.restore_item(item, partial)?;
            }
        }
        if event["type"] == "response.completed" && !self.pending.is_empty() {
            return Err("upstream completed without finishing client tool discovery".into());
        }
        Ok(true)
    }

    pub(crate) fn unfinished(&self) -> bool {
        !self.pending.is_empty()
    }

    fn restore_item(&mut self, item: &mut Value, added: bool) -> Result<(), String> {
        if item["type"] != "function_call" || item.get("namespace").is_some_and(|ns| !ns.is_null())
        {
            return Ok(());
        }
        if self.search_offered && item["name"] == SEARCH {
            let id = item["call_id"]
                .as_str()
                .filter(|i| !i.is_empty())
                .ok_or("upstream search call lacks a call_id")?;
            if let Some(item_id) = item["id"].as_str() {
                self.search_items.insert(item_id.to_owned());
            }
            if added {
                self.pending.insert(id.to_string());
            } else {
                self.pending.remove(id);
            }
            let args = if added {
                json!({})
            } else {
                client_search_arguments(
                    item["arguments"]
                        .as_str()
                        .ok_or("upstream search omitted its arguments")?,
                )?
            };
            let o = item.as_object_mut().expect("typed call");
            o.remove("name");
            o.insert("type".into(), json!("tool_search_call"));
            o.insert("execution".into(), json!("client"));
            o.insert("arguments".into(), args);
        } else if let Some((ns, name)) = item["name"].as_str().and_then(|n| self.namespaces.get(n))
        {
            item["name"] = json!(name);
            item["namespace"] = json!(ns);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn search() -> Value {
        json!({"type":"tool_search","execution":"client"})
    }
    fn tool(name: &str) -> Value {
        json!({"type":"function","name":name,"parameters":{"type":"object"}})
    }
    fn snapshot(role: &str, tools: Value) -> Value {
        json!({"type":"additional_tools","role":role,"tools":tools})
    }
    fn history(id: &str) -> [Value; 2] {
        [
            json!({"type":"tool_search_call","execution":"client","call_id":id,"arguments":{"query":"books"}}),
            json!({"type":"tool_search_output","execution":"client","call_id":id,"tools":[tool("lookup")]}),
        ]
    }
    #[test]
    fn only_match_current_search_and_paired_result() {
        let prior = history("old");
        let mut fresh = history("new");
        let start = json!({"type":"message","role":"user","content":"next"});
        let mut body = json!({"tools":[search()],"input":[prior[0],prior[1],start,fresh[1]]});
        assert_eq!(collect_active_tools(&body).unwrap(), json!([search()]));
        body["input"] = json!([start, fresh[0], fresh[1]]);
        assert_eq!(
            collect_active_tools(&body).unwrap(),
            json!([search(), tool("lookup")])
        );
        fresh[1]["call_id"] = json!("different");
        body["input"] = json!([start, fresh[0], fresh[1]]);
        assert_eq!(collect_active_tools(&body).unwrap(), json!([search()]));
    }
    #[test]
    fn current_lite_snapshot_cannot_be_reopened_by_replay() {
        let old = snapshot("developer", json!([search()]));
        let unrelated = snapshot("developer", json!([tool("current")]));
        let fresh = history("d");
        let mut body = json!({"input":[old,fresh[0],fresh[1],unrelated]});
        assert_eq!(
            collect_active_tools(&body).unwrap(),
            json!([tool("current")])
        );
        body["input"] = json!([snapshot("user", json!([search()])), fresh[0], fresh[1]]);
        assert_eq!(collect_active_tools(&body).unwrap(), json!([]));
        body["input"] =
            json!([old,fresh[0],fresh[1],{"type":"message","role":"user","content":"next"}]);
        assert_eq!(collect_active_tools(&body).unwrap(), json!([]));
        body["input"] = json!([old, fresh[0], fresh[1]]);
        assert_eq!(
            collect_active_tools(&body).unwrap(),
            json!([search(), tool("lookup")])
        );
        body["tools"] = json!([]);
        assert_eq!(collect_active_tools(&body).unwrap(), json!([]));
        body["tools"] = json!([search()]);
        body["tool_choice"] = json!("none");
        assert_eq!(collect_active_tools(&body).unwrap(), json!([]));
    }
    #[test]
    fn arguments_require_an_object_and_exact_whole_decimal_to_coerce() {
        assert_eq!(
            client_search_arguments(r#"{"limit":8.0,"query":"books"}"#).unwrap(),
            json!({"limit":8,"query":"books"})
        );
        for raw in [
            r#"{"limit":8.5}"#,
            r#"{"limit":8.0000000000000001}"#,
            r#"{"limit":9007199254740992.0}"#,
        ] {
            assert_eq!(
                client_search_arguments(raw).unwrap()["limit"].as_u64(),
                None
            );
        }
        assert!(client_search_arguments("[]").is_err());
    }
    #[test]
    fn incomplete_or_malformed_discovery_is_not_success_and_normal_tools_stay_functions() {
        let (_, mut bridge) =
            ResponsesSearch::prepare(&json!({"tools":[search(),tool("tool_search")]}), false)
                .unwrap()
                .unwrap();
        let mut regular = json!({"type":"response.output_item.done","item":{"type":"function_call","name":"tool_search","id":"fc_ordinary","call_id":"ordinary","arguments":"{}"}});
        assert!(bridge.restore(&mut regular).unwrap());
        assert_eq!(regular["item"]["type"], "function_call");
        let item = json!({"type":"function_call","name":SEARCH,"id":"fc_fixture","call_id":"d","arguments":""});
        let mut start = json!({"type":"response.output_item.added","item":item});
        assert!(bridge.restore(&mut start).unwrap());
        assert!(
            bridge
                .restore(&mut json!({"type":"response.completed","response":{"output":[]}}))
                .is_err()
        );
        let mut done = json!({"type":"response.output_item.done","item":item});
        done["item"]["arguments"] = json!("[]");
        assert!(bridge.restore(&mut done).is_err());
    }
}
