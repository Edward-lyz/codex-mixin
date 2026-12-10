use super::*;

fn client_search() -> Value {
    json!({"type":"tool_search","execution":"client","description":"Find books tools",
           "parameters":{"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"number"}}}})
}

fn upstream_chat_call(name: &str, id: &str, args: &str) -> String {
    let call = json!({"id":"chat-fixture","object":"chat.completion.chunk","choices":[{"index":0,
        "delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function",
        "function":{"name":name,"arguments":args}}]},"finish_reason":null}]});
    let end = json!({"id":"chat-fixture","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
    format!("data: {call}\n\ndata: {end}\n\ndata: [DONE]\n\n")
}

fn native_reply(item: Option<Value>) -> String {
    let mut events = Vec::new();
    if let Some(mut added) = item.clone() {
        added["status"] = json!("in_progress");
        added["arguments"] = json!("");
        events.push(json!({"type":"response.output_item.added","output_index":0,"item":added}));
        events.push(json!({"type":"response.function_call_arguments.delta","item_id":added["id"],"output_index":0,"delta":"{"}));
        events.push(json!({"type":"response.output_item.done","output_index":0,"item":item}));
    }
    events.push(json!({"type":"response.completed","response":{"id":"res_fixture","object":"response","status":"completed","model":"DeepSeek-V4-Flash","output":item.into_iter().collect::<Vec<_>>()}}));
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

async fn events(url: &str, body: &Value) -> Vec<Value> {
    let res = reqwest::Client::new()
        .post(format!("{url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(body)
        .send()
        .await
        .unwrap();
    let status = res.status();
    let data = res.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{data}");
    data.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|l| serde_json::from_str(l.trim()).ok())
        .collect()
}

async fn turn(url: &str, body: &Value) -> Value {
    let events = events(url, body).await;
    events
        .iter()
        .find(|e| e["type"] == "response.completed")
        .unwrap_or_else(|| panic!("missing completion: {events:?}"))["response"]
        .clone()
}

fn native_fixture_config(upstream: String, capability: Option<bool>) -> GatewayConfig {
    let mut config = test_config(upstream);
    configure_model_protocol(
        &mut config,
        "DeepSeek-V4-Flash",
        ProviderProtocol::OpenAiResponses,
        "/v1/responses",
    );
    config.providers[0]
        .cached_models
        .iter_mut()
        .find(|m| m.id == "DeepSeek-V4-Flash")
        .unwrap()
        .supports_tool_search = capability;
    config
}

// A protocol-speaking client owns local MCP discovery and invocation, not
// the gateway or the model. Each request reaches one loopback upstream only.
#[tokio::test]
async fn chat_deferred_client_discovers_invokes_and_revokes_mcp() {
    run_client(false).await;
}

#[tokio::test]
async fn responses_without_native_discovery_client_discovers_invokes_and_revokes_mcp() {
    run_client(true).await;
}

async fn run_client(native: bool) {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let upstream=spawn_router(Router::new().route(if native {"/v1/responses"} else {"/chat/completions"},post({
        let seen=seen.clone();
        move |Json(v):Json<Value>|{
            let mut log=seen.lock().unwrap();
            log.push(v);
            let call=match log.len(){
                1=>Some((if native{"mixin_client_tool_search"}else{"tool_search"},"discovery-id",r#"{"query":"book","limit":8.0}"#)),
                2=>Some(("mcp__shelf__lookup","lookup-id",r#"{"isbn":"12"}"#)),
                _=>None,
            };
            let resp=if native{native_reply(call.map(|(name,id,args)|json!({"type":"function_call","id":format!("fc_{id}"),"status":"completed","call_id":id,"name":name,"arguments":args})))}
                else{call.map_or_else(openai_chat_sse,|(n,i,a)|upstream_chat_call(n,i,a))};
            async move {([(header::CONTENT_TYPE,"text/event-stream")],resp)}
        }
    }))).await;
    let config = if native {
        native_fixture_config(upstream, Some(false))
    } else {
        let mut c = test_config(upstream);
        configure_openai_chat(&mut c, "/chat/completions");
        c
    };
    let gateway = spawn_gateway_with_config(config).await;
    let invocations = Arc::new(Mutex::new(Vec::new()));
    let mcp=spawn_router(Router::new().route("/mcp",post({
        let invocations=invocations.clone();
        move |Json(v): Json<Value>| {
            invocations.lock().unwrap().push(v.clone());
            async move {
                let result=match v["method"].as_str().unwrap() {
                    "tools/list" => json!({"tools":[{"name":"lookup","inputSchema":{"type":"object","properties":{"isbn":{"type":"string"}}}}]}),
                    "tools/call" => {assert_eq!(v["params"],json!({"name":"lookup","arguments":{"isbn":"12"}}));
                        json!({"content":[{"type":"text","text":"shelf-result-12"}]})},
                    _ => panic!("unexpected MCP method"),
                };
                Json(json!({"jsonrpc":"2.0","id":v["id"],"result":result}))
            }
        }
    }))).await;
    let call_mcp = |id: i32, method: &str, params: Value| {
        reqwest::Client::new()
            .post(format!("{mcp}/mcp"))
            .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .send()
    };
    let mut request = responses_request();
    let dir = json!({"type":"namespace","name":"mcp__shelf","defer_loading":true,"tools":[
        {"type":"function","name":"lookup","description":"current schema","parameters":{"type":"object","properties":{"isbn":{"type":"string"}}}},
        {"type":"function","name":"sibling","parameters":{"type":"object"}}]});
    request["tools"] = json!([client_search(), dir]);
    let first_events = events(&gateway, &request).await;
    assert!(
        !first_events
            .iter()
            .any(|e| e["type"] == "response.function_call_arguments.delta")
    );
    let first = first_events
        .iter()
        .find(|e| e["type"] == "response.completed")
        .unwrap_or_else(|| panic!("{first_events:?}"));
    let discovery = first["response"]["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "tool_search_call")
        .unwrap()
        .clone();
    assert_eq!(discovery["execution"], "client");
    assert_eq!(discovery["call_id"], "discovery-id");
    assert_eq!(discovery["arguments"]["limit"].as_u64(), Some(8));
    assert!(invocations.lock().unwrap().is_empty());
    let listed: Value = call_mcp(1, "tools/list", json!({}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let definition = &listed["result"]["tools"][0];
    let found = json!({"type":"tool_search_output","execution":"client","call_id":discovery["call_id"],"tools":[{
        "type":"namespace","name":"mcp__shelf","tools":[{"type":"function","name":definition["name"],"defer_loading":true,"description":"stale schema","parameters":definition["inputSchema"]}]
    }]});
    request["input"]
        .as_array_mut()
        .unwrap()
        .extend([discovery, found]);
    let second = turn(&gateway, &request).await;
    let call = second["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call")
        .unwrap()
        .clone();
    assert_eq!(call["namespace"], "mcp__shelf");
    assert_eq!(call["name"], "lookup");
    assert_eq!(call["call_id"], "lookup-id");
    let args: Value = serde_json::from_str(call["arguments"].as_str().unwrap()).unwrap();
    let invoked: Value = call_mcp(
        2,
        "tools/call",
        json!({"name":call["name"],"arguments":args}),
    )
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    request["input"].as_array_mut().unwrap().extend([call,json!({"type":"function_call_output","call_id":"lookup-id","output":invoked["result"]["content"][0]["text"]})]);
    assert_eq!(turn(&gateway, &request).await["status"], "completed");
    request["tools"] = json!([]);
    assert_eq!(turn(&gateway, &request).await["status"], "completed");
    let wires = seen.lock().unwrap();
    assert_eq!(wires.len(), 4);
    assert_eq!(wires[0]["tools"].as_array().unwrap().len(), 1);
    let schema = |t: &Value| {
        if native {
            t.clone()
        } else {
            t["function"].clone()
        }
    };
    assert_eq!(
        schema(&wires[0]["tools"][0])["name"],
        if native {
            "mixin_client_tool_search"
        } else {
            "tool_search"
        }
    );
    let available: Vec<_> = wires[1]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(schema)
        .collect();
    assert_eq!(
        available.len(),
        2,
        "an unreturned sibling must not become callable"
    );
    assert!(
        available
            .iter()
            .any(|t| t["name"] == "mcp__shelf__lookup" && t["description"] == "current schema")
    );
    if native {
        let items = wires[2]["input"].as_array().unwrap();
        assert!(items.iter().any(|i| i["type"] == "function_call_output"
            && i["call_id"] == "lookup-id"
            && i["output"] == "shelf-result-12"));
        assert!(
            items
                .iter()
                .all(|i| i["type"] != "tool_search_call" && i["type"] != "tool_search_output")
        );
    } else {
        assert!(
            wires[2]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "tool"
                    && m["tool_call_id"] == "lookup-id"
                    && m["content"] == "shelf-result-12")
        );
    }
    assert!(
        wires[3]
            .get("tools")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty),
        "a previous result is not authority on a no-tools turn"
    );
    assert_eq!(invocations.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn native_discovery_remains_native_for_known_supported_and_unknown_models() {
    for capability in [Some(true), None] {
        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let upstream = spawn_router(Router::new().route(
            "/v1/responses",
            post({
                let seen = seen.clone();
                move |Json(v): Json<Value>| {
                    seen.lock().unwrap().push(v);
                    async {
                        (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            native_reply(None),
                        )
                    }
                }
            }),
        ))
        .await;
        let gateway = spawn_gateway_with_config(native_fixture_config(upstream, capability)).await;
        let mut body = responses_request();
        body["tools"] = json!([client_search()]);
        let opaque = json!({"type":"reasoning","id":"rs_fixture","encrypted_content":"opaque-fixture","summary":[]});
        body["input"].as_array_mut().unwrap().push(opaque.clone());
        assert_eq!(turn(&gateway, &body).await["status"], "completed");
        let log = seen.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0]["tools"], body["tools"]);
        assert!(log[0]["input"].as_array().unwrap().contains(&opaque));
    }
}
