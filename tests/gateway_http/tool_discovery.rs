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

async fn turn(url: &str, body: &Value) -> Value {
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
    serde_json::from_str(&data).unwrap()
}

// This is a protocol-speaking client, not the gateway executing a tool. The
// local MCP endpoint receives exactly tools/list and tools/call from this client.
#[tokio::test]
async fn client_discovers_then_calls_mcp_tool_through_chat_without_reauthorizing_history() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let upstream = spawn_router(Router::new().route(
        "/chat/completions",
        post({
            let seen = seen.clone();
            move |Json(v): Json<Value>| {
                let mut log = seen.lock().unwrap();
                log.push(v);
                let body = match log.len() {
                    1 => upstream_chat_call(
                        "tool_search",
                        "discovery-id",
                        r#"{"query":"book","limit":8.0}"#,
                    ),
                    2 => upstream_chat_call("mcp__shelf__lookup", "lookup-id", r#"{"isbn":"12"}"#),
                    _ => openai_chat_sse(),
                };
                async move { ([(header::CONTENT_TYPE, "text/event-stream")], body) }
            }
        }),
    ))
    .await;
    let mut config = test_config(upstream);
    configure_openai_chat(&mut config, "/chat/completions");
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
    let call_mcp = |id, method, params| {
        reqwest::Client::new()
            .post(format!("{mcp}/mcp"))
            .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .send()
    };
    let mut request = responses_request();
    request["stream"] = false.into();
    request["tools"] = json!([client_search()]);
    let first = turn(&gateway, &request).await;
    let discovery = first["output"]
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
        "type":"namespace","name":"mcp__shelf","tools":[{"type":"function","name":definition["name"],"defer_loading":true,"parameters":definition["inputSchema"]}]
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
    assert_eq!(wires[0]["tools"][0]["function"]["name"], "tool_search");
    assert!(
        wires[1]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "mcp__shelf__lookup")
    );
    assert!(
        wires[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "tool"
                && m["tool_call_id"] == "lookup-id"
                && m["content"] == "shelf-result-12")
    );
    assert!(
        wires[3]
            .get("tools")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty),
        "a previous result is not authority on a no-tools turn"
    );
    assert_eq!(invocations.lock().unwrap().len(), 2);
}
