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
    // The generic custom adapter routes by endpoint configuration, unlike
    // adapters that explicitly support a per-model protocol override.
    let provider = &mut config.providers[0];
    provider.protocol = ProviderProtocol::OpenAiResponses;
    provider.api_path = "/v1/responses".to_owned();
    let model = provider
        .cached_models
        .iter_mut()
        .find(|m| m.id == "DeepSeek-V4-Flash")
        .unwrap();
    model.supports_function_tools = Some(true);
    model.supports_tool_search = capability;
    config
}

async fn discovery_upstream(native: bool) -> (String, Arc<Mutex<Vec<Value>>>) {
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
    (upstream, seen)
}

async fn local_mcp() -> (String, Arc<Mutex<Vec<Value>>>) {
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
    (mcp, invocations)
}

async fn projected_catalog(gateway: &str) -> Value {
    let catalog: Value = reqwest::Client::new()
        .get(format!("{gateway}/v1/codex-model-catalog"))
        .bearer_auth("gateway-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["slug"] == "DeepSeek-V4-Flash-custom")
        .unwrap()
        .clone()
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

#[tokio::test]
async fn messages_client_discovers_invokes_and_revokes_mcp_from_catalog() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post({
            let seen = seen.clone();
            move |Json(body): Json<Value>| {
                let mut log = seen.lock().unwrap();
                log.push(body);
                let reply = match log.len() {
                    1 => tool_sse_with_id(
                        "discovery-id",
                        "tool_search",
                        json!({"query":"book","limit":8.0}),
                    ),
                    2 => tool_sse_with_id("lookup-id", "mcp__shelf__lookup", json!({"isbn":"12"})),
                    _ => text_sse(),
                };
                async move { ([(header::CONTENT_TYPE, "text/event-stream")], reply) }
            }
        }),
    ))
    .await;
    let mut config = test_config(upstream);
    let model = &mut config.providers[0].cached_models[0];
    model.supports_function_tools = Some(true);
    model.supports_tool_search = Some(false);
    model.supports_web_search = Some(false);
    let gateway = spawn_gateway_with_config(config).await;
    let mut request = catalog_request(&gateway, true).await;
    assert!(seen.lock().unwrap().is_empty());
    let (mcp, invocations) = local_mcp().await;
    discover_one(&gateway, &mcp, &mut request, &invocations).await;
    invoke_one(&gateway, &mcp, &mut request).await;
    assert_eq!(turn(&gateway, &request).await["status"], "completed");
    request["tools"] = json!([]);
    assert_eq!(turn(&gateway, &request).await["status"], "completed");
    assert_eq!(invocations.lock().unwrap().len(), 2);

    let wires = seen.lock().unwrap();
    assert_eq!(wires.len(), 4);
    assert_eq!(wires[0]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(wires[0]["tools"][0]["name"], "tool_search");
    assert_eq!(wires[0]["tools"][0]["input_schema"]["type"], "object");
    assert_eq!(wires[1]["tools"].as_array().unwrap().len(), 2);
    assert_eq!(wires[1]["tools"][1]["name"], "mcp__shelf__lookup");
    assert_eq!(wires[1]["tools"][1]["description"], "current schema");
    let result = &wires[2]["messages"].as_array().unwrap().last().unwrap()["content"][0];
    assert_eq!(result["tool_use_id"], "lookup-id");
    assert_eq!(result["content"], "shelf-result-12");
    assert!(
        wires[3]
            .get("tools")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
    );
}

#[tokio::test]
async fn messages_web_search_alone_does_not_advertise_client_discovery() {
    let (upstream, seen) = spawn_mock_upstream(MockMode::Text).await;
    for (functions, search) in [
        (None, Some(false)),
        (Some(false), Some(false)),
        (Some(true), None),
    ] {
        let mut config = test_config(upstream.clone());
        let model = &mut config.providers[0].cached_models[0];
        model.supports_function_tools = functions;
        model.supports_tool_search = search;
        model.supports_web_search = Some(true);
        let gateway = spawn_gateway_with_config(config).await;
        assert_eq!(
            projected_catalog(&gateway).await["supports_search_tool"],
            false
        );
    }
    assert!(seen.lock().unwrap().is_empty());
}

async fn run_client(native: bool) {
    let (upstream, seen) = discovery_upstream(native).await;
    let config = if native {
        native_fixture_config(upstream, Some(false))
    } else {
        let mut c = test_config(upstream);
        configure_openai_chat(&mut c, "/chat/completions");
        c.providers[0].cached_models[0].supports_function_tools = Some(true);
        c.providers[0].cached_models[0].supports_tool_search = Some(false);
        c
    };
    let gateway = spawn_gateway_with_config(config).await;
    let mut request = catalog_request(&gateway, native).await;
    assert!(
        seen.lock().unwrap().is_empty(),
        "reading both directories must not infer"
    );
    let (mcp, invocations) = local_mcp().await;
    discover_one(&gateway, &mcp, &mut request, &invocations).await;
    invoke_one(&gateway, &mcp, &mut request).await;
    assert_eq!(turn(&gateway, &request).await["status"], "completed");
    request["tools"] = json!([]);
    assert_eq!(turn(&gateway, &request).await["status"], "completed");
    assert_wires(native, &seen.lock().unwrap());
    assert_eq!(invocations.lock().unwrap().len(), 2);
}

async fn catalog_request(gateway: &str, closed_directory: bool) -> Value {
    let projected = projected_catalog(gateway).await;
    assert_eq!(projected["supports_search_tool"], true);
    let raw: Value = reqwest::Client::new()
        .get(format!("{gateway}/v1/models"))
        .bearer_auth("gateway-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        raw["data"][0]["supports_tool_search"], false,
        "bridge is not native upstream support"
    );

    let mut request = responses_request();
    let dir = json!({"type":"namespace","name":"mcp__shelf","defer_loading":true,"tools":[
        {"type":"function","name":"lookup","description":"current schema","parameters":{"type":"object","properties":{"isbn":{"type":"string"}}}},
        {"type":"function","name":"sibling","parameters":{"type":"object"}}]});
    if projected["supports_search_tool"] == true {
        // Standard Codex can send a pinned MCP namespace while omitting all
        // deferred MCP tools. The other fixture supplies a closed directory.
        let pinned = json!({"type":"namespace","name":"mcp__desk","tools":[{"type":"function","name":"clock","parameters":{"type":"object"}}]});
        request["tools"] = json!([client_search(), if closed_directory { dir } else { pinned }]);
    }
    request
}

async fn mcp_request(mcp: &str, id: i32, method: &str, params: Value) -> Value {
    reqwest::Client::new()
        .post(format!("{mcp}/mcp"))
        .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn discover_one(
    gateway: &str,
    mcp: &str,
    request: &mut Value,
    invocations: &Mutex<Vec<Value>>,
) {
    let first_events = events(gateway, request).await;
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
    let listed: Value = mcp_request(mcp, 1, "tools/list", json!({})).await;
    let definition = &listed["result"]["tools"][0];
    let found = json!({"type":"tool_search_output","execution":"client","call_id":discovery["call_id"],"tools":[{
        "type":"namespace","name":"mcp__shelf","tools":[{"type":"function","name":definition["name"],"defer_loading":true,"description":"from client discovery","parameters":definition["inputSchema"]}]
    }]});
    request["input"]
        .as_array_mut()
        .unwrap()
        .extend([discovery, found]);
}

async fn invoke_one(gateway: &str, mcp: &str, request: &mut Value) {
    let second = turn(gateway, request).await;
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
    let invoked: Value = mcp_request(
        mcp,
        2,
        "tools/call",
        json!({"name":call["name"],"arguments":args}),
    )
    .await;
    request["input"].as_array_mut().unwrap().extend([call,json!({"type":"function_call_output","call_id":"lookup-id","output":invoked["result"]["content"][0]["text"]})]);
}

fn assert_wires(native: bool, wires: &[Value]) {
    assert_eq!(wires.len(), 4);
    assert_eq!(
        wires[0]["tools"].as_array().unwrap().len(),
        if native { 1 } else { 2 }
    );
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
        if native { 2 } else { 3 },
        "an unreturned sibling must not become callable"
    );
    let description = if native {
        "current schema"
    } else {
        "from client discovery"
    };
    assert!(
        available
            .iter()
            .any(|t| t["name"] == "mcp__shelf__lookup" && t["description"] == description)
    );
    if !native {
        assert_eq!(schema(&wires[0]["tools"][1])["name"], "mcp__desk__clock");
        assert!(available.iter().any(|t| t["name"] == "mcp__desk__clock"));
    }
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
}

#[tokio::test]
async fn native_messages_keeps_declared_tool_references_through_context_and_replay() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let client = reqwest::Client::new();
    let send = |body: &Value| {
        client
            .post(format!("{gateway}/v1/messages"))
            .bearer_auth("gateway-key")
            .header("x-session-id", "native-client-tool-search")
            .json(body)
            .send()
    };
    let reference = json!({"type":"tool_reference","tool_name":"books_read","cache_control":{"type":"ephemeral"}});
    let source_id = format!("search-a_ts_gemini_{}", "Q".repeat(96));
    let mut body = json!({
        "model":"DeepSeek-V4-Flash-custom","stream":true,"max_tokens":1024,
        "tools":[
            {"name":"ToolSearch","input_schema":{"type":"object"}},
            {"name":"books_read","input_schema":{"type":"object"},"defer_loading":true}
        ],
        "messages":[
            {"role":"user","content":"Find the book reader."},
            {"role":"assistant","content":[
                {"type":"tool_use","id":source_id,"name":"ToolSearch","input":{"query":"books"}},
                {"type":"tool_use","id":"search-b","name":"ToolSearch","input":{"query":"reader"}}
            ]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":source_id,"content":[{"type":"text","text":"books_read"},reference]},
                {"type":"tool_result","tool_use_id":"search-b","content":[
                    {"type":"text","text":"books_read"},{"type":"tool_reference","tool_name":"books_read"}
                ]}
            ]}
        ]
    });
    for replay in [false, true] {
        if replay {
            body["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":"hello codex"}),
                json!({"role":"user","content":"Read the first page."}),
            ]);
        }
        let response = send(&body).await.unwrap();
        let status = response.status();
        let stream = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{stream}");
        assert!(stream.contains("message_stop"), "{stream}");
        let captured = requests.lock().unwrap();
        let sent = captured.last().unwrap();
        let messages = sent["messages"].as_array().unwrap();
        assert_eq!(messages[2]["role"], "user");
        let results = messages[2]["content"].as_array().unwrap();
        assert_eq!(messages[1]["content"], body["messages"][1]["content"]);
        for (index, call_id) in [source_id.as_str(), "search-b"].into_iter().enumerate() {
            assert_eq!(results[index]["tool_use_id"], call_id);
            assert_eq!(results[index], body["messages"][2]["content"][index]);
        }
        // The context note joins the last user turn. On replay, that is
        // the follow-up question, not the historical tool results.
        let state = if replay {
            assert_eq!(results.len(), 2);
            let follow_up = messages.last().unwrap();
            assert_eq!(follow_up["role"], "user");
            let parts = follow_up["content"].as_array().unwrap();
            assert_eq!(parts.len(), 2);
            assert_eq!(parts[0]["text"], body["messages"][4]["content"]);
            &parts[1]
        } else {
            assert_eq!(results.len(), 3);
            &results[2]
        };
        assert_eq!(state["type"], "text");
        let note = state["text"].as_str().unwrap();
        assert!(note.starts_with("<context_state>\n") && note.ends_with("</context_state>"));
        assert_eq!(sent["tools"][1], body["tools"][1]);
        assert!(!sent.to_string().contains("__mixin_native_block"));
    }
    for invalid in [
        json!([{"type":"tool_reference","tool_name":"undeclared"}]),
        json!([{"type":"tool_reference"}]),
        json!([reference,{"type":"image","source":{"type":"url","url":"https://example.invalid/book.png"}}]),
    ] {
        body["messages"][2]["content"][0]["content"] = invalid;
        let response = send(&body).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(requests.lock().unwrap().len(), 2);

    let (chat_url, chat_requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(chat_url);
    configure_openai_chat(&mut config, "/chat/completions");
    let chat = spawn_gateway_with_config(config).await;
    body["messages"][2]["content"][0]["content"] = json!([reference]);
    let response = client
        .post(format!("{chat}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(chat_requests.lock().unwrap().is_empty());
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
        assert_eq!(
            projected_catalog(&gateway).await["supports_search_tool"],
            capability.unwrap_or(false)
        );
        let mut body = responses_request();
        body["previous_response_id"] = json!("resp_opaque-fixture");
        body["tools"] = json!([client_search()]);
        let opaque = json!({"type":"reasoning","id":"rs_fixture","encrypted_content":"opaque-fixture","summary":[]});
        body["input"].as_array_mut().unwrap().push(opaque.clone());
        assert_eq!(turn(&gateway, &body).await["status"], "completed");
        let log = seen.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0]["tools"], body["tools"]);
        assert_eq!(log[0]["previous_response_id"], body["previous_response_id"]);
        assert!(log[0]["input"].as_array().unwrap().contains(&opaque));
    }
}

#[tokio::test]
async fn unresolved_discovery_on_opaque_custom_responses_requires_history_without_a_post() {
    let (upstream, seen) = discovery_upstream(true).await;
    let gateway = spawn_gateway_with_config(native_fixture_config(upstream, Some(false))).await;
    let mut q = responses_request();
    q["previous_response_id"] = json!("resp_opaque");
    q["tools"] = json!([client_search()]);
    q["input"] =
        json!([{"type":"tool_search_output","execution":"client","call_id":"d","tools":[]}]);
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&q)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(response.text().await.unwrap().contains("full history"));
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn context_keeps_current_lite_search_and_waits_for_client_when_internal_tool_is_also_requested()
 {
    for guidance_only in [false, true] {
        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let upstream=spawn_router(Router::new().route("/v1/responses",post({
            let seen=seen.clone();
            move |Json(v):Json<Value>| {let mut log=seen.lock().unwrap();log.push(v);
                let first=log.len()==1;
                async move{
                    let mut output=vec![json!({"id":"fc_d","status":"completed","type":"function_call","name":"mixin_client_tool_search","arguments":"{\"query\":\"books\"}","call_id":"d"})];
                    if !guidance_only{output.push(json!({"id":"fc_ctx","status":"completed","type":"function_call","name":"mixin_context_status","arguments":"{}","call_id":"ctx"}));}
                    if !first{output.clear();}
                    let event=json!({"type":"response.completed","response":{"status":"completed","id":"resp_ctx","output":output}});
                    ([(header::CONTENT_TYPE,"text/event-stream")],format!("event: response.completed\ndata: {event}\n\n"))
                }
            }
        }))).await;
        let mut config = native_fixture_config(upstream, Some(false));
        config.context.enabled = true;
        config.context.guidance_only = guidance_only;
        let gateway = spawn_gateway_with_config(config).await;
        let mut body = responses_request();
        body.as_object_mut().unwrap().remove("tools");
        body["input"].as_array_mut().unwrap().insert(
            0,
            json!({"type":"additional_tools","role":"developer","tools":[client_search()]}),
        );
        let reply = reqwest::Client::new()
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("x-session-id", "fixture-context-tool-discovery")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        let data = reply.text().await.unwrap();
        assert!(
            data.contains("tool_search_call") && data.contains("response.completed"),
            "{data}"
        );
        assert!(!data.contains("mixin_context_status"), "{data}");
        let log = seen.lock().unwrap();
        assert_eq!(
            log.len(),
            1,
            "client discovery must not run another model turn"
        );
        assert!(
            log[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "mixin_client_tool_search")
        );
    }
}

fn assert_configured_route_migration(config: &GatewayConfig, expected_routes: &[(&str, bool)]) {
    use codex_mixin::catalog::migrate_managed_model_metadata_with_config;

    let unmanaged = json!({"slug":"auto/gemini-backup","supports_search_tool":true});
    let mut models: Vec<_> = expected_routes
        .iter()
        .map(|(slug, expected)| {
            json!({
                "slug":slug,
                "codex_mixin_managed":true,
                "supports_search_tool": !expected,
            })
        })
        .collect();
    models.push(unmanaged.clone());
    let mut catalog = json!({"models":models});
    assert!(migrate_managed_model_metadata_with_config(&mut catalog, config).unwrap());
    for (index, (slug, expected)) in expected_routes.iter().enumerate() {
        assert_eq!(catalog["models"][index]["slug"], *slug);
        assert_eq!(
            catalog["models"][index]["supports_search_tool"], *expected,
            "{slug}"
        );
    }
    assert_eq!(catalog["models"][expected_routes.len()], unmanaged);
    let saved = catalog.clone();
    assert!(!migrate_managed_model_metadata_with_config(&mut catalog, config).unwrap());
    assert_eq!(catalog, saved);
}

#[tokio::test]
async fn route_discovery_requires_every_possible_member_and_preserves_client_ownership() {
    let (upstream, seen) = discovery_upstream(true).await;
    let mut config = native_fixture_config(upstream, Some(false));
    for model in &mut config.providers[0].cached_models {
        match model.id.as_str() {
            "panel-a" | "final" => model.supports_tool_search = Some(true),
            "panel-b" => model.supports_web_search = Some(true),
            _ => {}
        }
    }
    let route = |id: &str, fallback: &str| FailoverRoute {
        id: Some(id.into()),
        source: "DeepSeek-V4-Flash-custom".into(),
        fallbacks: vec![fallback.into()],
    };
    config.failover_routes = vec![
        route("books", "panel-a-custom"),
        route("gemini-backup", "panel-b-custom"),
        route("retired", "removed-custom"),
    ];
    let schedule = |id: &str, member: &str| FusionProfile {
        id: id.into(),
        mode: FusionMode::TimeRotation,
        time_routes: vec![FusionTimeRoute {
            start_minute: 0,
            end_minute: 720,
            model: member.into(),
        }],
        ..fusion_profile()
    };
    config.fusion_profiles = vec![
        schedule("hours", "DeepSeek-V4-Flash-custom"),
        schedule("partial", "panel-b-custom"),
        fusion_profile(),
    ];
    let expected_routes = [
        ("auto/books", true),
        ("auto/gemini-backup", false),
        ("auto/retired", false),
        ("auto/hours", true),
        ("auto/partial", false),
        ("auto/default", false),
    ];
    assert_configured_route_migration(&config, &expected_routes);
    assert_configured_route_migration(&config, &[("mixin/fusion/hours", true)]);
    let gateway = spawn_gateway_with_config(config).await;
    let read = async |path: &str| {
        reqwest::Client::new()
            .get(format!("{gateway}/v1/{path}"))
            .bearer_auth("gateway-key")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let catalog = read("codex-model-catalog").await;
    let raw = read("models").await;
    for (slug, expected) in expected_routes {
        let entry = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["slug"] == slug)
            .unwrap();
        assert_eq!(entry["supports_search_tool"], expected, "{slug}");
        let model = raw["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == slug)
            .unwrap();
        assert!(model.get("supports_tool_search").is_none(), "{slug}");
        assert!(
            model.get("gateway_client_search_bridge").is_none(),
            "{slug}"
        );
    }
    assert!(seen.lock().unwrap().is_empty());
    let mut request = responses_request();
    request["model"] = json!("auto/books");
    request["tools"] = json!([client_search()]);
    let reply = turn(&gateway, &request).await;
    assert_eq!(reply["model"], "auto/books");
    assert_eq!(reply["output"][0]["type"], "tool_search_call");
    assert_eq!(reply["output"][0]["execution"], "client");
    assert_eq!(reply["output"][0]["call_id"], "discovery-id");
    let log = seen.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["tools"][0]["name"], "mixin_client_tool_search");
}

// Reduced from Codex 0.180.0-alpha.5.1's two-turn Responses Lite wire.
// The typed window prefix distinguishes incremental declarations from an
// ordinary replay where an earlier user turn granted additional_tools.
fn lite_window_message(text: &str, kind: &str) -> Value {
    json!({"type":"message","role":"developer","content":[{"type":"input_text","text":text}],
        "internal_chat_message_metadata_passthrough":{
            "content_item_kinds":[kind],"content_item_metadata":[{"provenance":{"type":"harness","hook":false}}]}})
}

#[tokio::test]
async fn lite_window_keeps_local_tool_schemas_and_applies_typed_withdrawals() {
    let local = |name: &str, arg: &str| {
        json!({"type":"function","name":name,
        "parameters":{"type":"object","properties":{(arg):{"type":"integer"}}}})
    };
    let ns = |tools: Vec<Value>| json!({"type":"namespace","name":"functions","tools":tools});
    let inventory =
        |tools: Vec<Value>| json!({"type":"additional_tools","role":"developer","tools":tools});
    let exec = local("exec_command", "current_arg");
    let latest = local("exec_command", "revised_arg");
    let dropped = local("retired", "key");
    let stable = local("retained", "id");
    let added = local("added", "size");
    for capability in [Some(false), None] {
        let (upstream, seen) = discovery_upstream(true).await;
        let gateway = spawn_gateway_with_config(native_fixture_config(upstream, capability)).await;
        let mut body = responses_request();
        body.as_object_mut().unwrap().remove("tools");
        body["input"] = json!([
            inventory(vec![ns(vec![exec.clone(),dropped.clone(),stable.clone()]),client_search()]),
            lite_window_message("Fixture policy", "model.base_instructions"),
            {"type":"message","role":"user","content":"first"},
            {"type":"message","role":"assistant","content":"done"},
            {"type":"message","role":"user","content":"next"}
        ]);
        let send = |body: Value| {
            let url = format!("{gateway}/v1/responses");
            async move {
                let response = reqwest::Client::new()
                    .post(url)
                    .bearer_auth("gateway-key")
                    .header("x-openai-internal-codex-responses-lite", "true")
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{}",
                    response.text().await.unwrap()
                );
            }
        };
        let unnegotiated = body.clone();
        send(body.clone()).await;
        let first = seen.lock().unwrap()[0].clone();
        if capability.is_none() {
            assert_eq!(first["input"], body["input"]);
            assert!(first.get("tools").is_none());
            continue;
        }
        assert!(
            first["tools"]
                .as_array()
                .is_some_and(|ts| ts.contains(&ns(vec![
                    exec.clone(),
                    dropped.clone(),
                    stable.clone()
                ]))),
            "{first}"
        );
        let input = body["input"].as_array_mut().unwrap();
        input.push(inventory(vec![ns(vec![latest.clone(), added.clone()])]));
        let mut removal = lite_window_message(
            "Withdrawn:\n- functions.retired",
            "tools.removed_definition",
        );
        removal["internal_chat_message_metadata_passthrough"]["content_item_metadata"][0]["provenance"] =
            json!({"type":"tool"});
        input.push(removal);
        input.push(json!({"type":"message","role":"user","content":"The following tools are no longer available.\n- functions.exec_command"}));
        send(body.clone()).await;
        let wire = seen.lock().unwrap()[1].clone();
        let group = wire["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "functions")
            .unwrap();
        assert_eq!(group["tools"], json!([latest, stable, added]));
        body["tools"] = json!([]);
        send(body.clone()).await;
        assert_eq!(seen.lock().unwrap()[2]["tools"], json!([]));
        let hosted = json!({"type":"web_search","search_context_size":"medium"});
        let deferred = json!({"type":"function","name":"archived","defer_loading":true,"parameters":{"type":"object","properties":{}}});
        body["tools"] = json!([hosted, deferred]);
        send(body.clone()).await;
        assert_eq!(seen.lock().unwrap()[3]["tools"], body["tools"]);
        let _ = turn(&gateway, &unnegotiated).await; // identical payload; no Lite negotiation
        assert!(seen.lock().unwrap()[4].get("tools").is_none());
    }
}

#[tokio::test]
async fn lite_window_continues_only_on_its_bound_context_socket() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let upstream = spawn_router(Router::new().route(
        "/v1/responses",
        post({
            let seen = seen.clone();
            move |Json(request): Json<Value>| {
                let mut requests = seen.lock().unwrap();
                requests.push(request);
                let reply = native_reply(None)
                    .replace("res_fixture", &format!("resp_window_{}", requests.len()));
                async move { ([(header::CONTENT_TYPE, "text/event-stream")], reply) }
            }
        }),
    ))
    .await;
    let database = tempfile::tempdir().unwrap();
    let mut config = native_fixture_config(upstream, Some(false));
    config.context.enabled = true;
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let handshake = || {
        let mut r = format!("{}/v1/responses", gateway.replacen("http://", "ws://", 1))
            .into_client_request()
            .unwrap();
        r.headers_mut()
            .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
        r.headers_mut()
            .insert("x-session-id", "lite-window-socket".parse().unwrap());
        r
    };
    let (mut socket, _) = connect_async(handshake()).await.unwrap();
    let tool = |name: &str| json!({"type":"function","name":name,"parameters":{"type":"object","properties":{}}});
    let inv =
        |tools: Vec<Value>| json!({"type":"additional_tools","role":"developer","tools":tools});
    let user = json!({"type":"message","role":"user","content":"observe"});
    let mut previous = Value::Null;
    for step in 0..3 {
        let input = match step {
            0 => json!([
                inv(vec![tool("read"), tool("retired"), client_search()]),
                lite_window_message("Fixture policy", "model.base_instructions"),
                user
            ]),
            1 => json!([user]),
            _ => json!([
                inv(vec![tool("added")]),
                lite_window_message("Withdrawn:\n- retired", "tools.removed_definition"),
                user
            ]),
        };
        let mut body = json!({"type":"response.create","model":"DeepSeek-V4-Flash-custom","stream":true,"input":input,
         "client_metadata":{"ws_request_header_x_openai_internal_codex_responses_lite":"true"}});
        if step != 0 {
            body["previous_response_id"] = previous;
        }
        socket
            .send(WsMessage::Text(body.to_string().into()))
            .await
            .unwrap();
        let frames = websocket_response_frames(&mut socket).await;
        previous = frames
            .iter()
            .filter_map(|f| serde_json::from_str::<Value>(f).ok())
            .find(|e| e["type"] == "response.completed")
            .unwrap_or_else(|| panic!("{frames:?}"))["response"]["id"]
            .clone();
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), step + 1);
        let tools = requests.last().unwrap()["tools"].as_array().unwrap();
        assert!(tools.contains(&tool("read")));
        assert_eq!(tools.contains(&tool("retired")), step < 2);
        assert_eq!(tools.contains(&tool("added")), step == 2);
    }
    socket.close(None).await.unwrap();
    let (mut fresh, _) = connect_async(handshake()).await.unwrap();
    let delta = json!({"type":"response.create","model":"DeepSeek-V4-Flash-custom","stream":true,
        "previous_response_id":previous,"input":[user],"client_metadata":{"ws_request_header_x_openai_internal_codex_responses_lite":"true"}});
    fresh
        .send(WsMessage::Text(delta.to_string().into()))
        .await
        .unwrap();
    let frames = websocket_response_frames(&mut fresh).await;
    assert!(
        frames
            .iter()
            .any(|f| f.contains("current tool declarations")),
        "{frames:?}"
    );
    assert_eq!(seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn lite_window_projects_per_failover_seat_including_read_only_checkpoints() {
    for native_first in [true, false] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let upstream = spawn_router(Router::new().route(
            "/v1/responses",
            post({
                let seen = seen.clone();
                move |Json(body): Json<Value>| {
                    let primary = body["model"] == "DeepSeek-V4-Flash";
                    seen.lock().unwrap().push(body);
                    async move {
                        if primary {
                            (StatusCode::SERVICE_UNAVAILABLE, "synthetic maintenance")
                                .into_response()
                        } else {
                            (
                                [(header::CONTENT_TYPE, "text/event-stream")],
                                native_reply(None),
                            )
                                .into_response()
                        }
                    }
                }
            }),
        ))
        .await;
        let mut cfg = native_fixture_config(upstream, (!native_first).then_some(false));
        let backup = cfg.providers[0]
            .cached_models
            .iter_mut()
            .find(|m| m.id == "panel-a")
            .unwrap();
        backup.supports_function_tools = Some(true);
        backup.supports_tool_search = native_first.then_some(false);
        cfg.failover_routes = vec![FailoverRoute {
            id: Some("fixture".into()),
            source: "DeepSeek-V4-Flash-custom".into(),
            fallbacks: vec!["panel-a-custom".into()],
        }];
        let tool = json!({"type":"function","name":"local_read","parameters":{"type":"object","properties":{"id":{"type":"integer"}}}});
        let inv = json!({"type":"additional_tools","role":"developer","tools":[tool]});
        let base = lite_window_message("Fixture policy", "model.base_instructions");
        let user = json!({"type":"message","role":"user","content":"read"});
        let old = json!({"type":"message","role":"assistant","content":"earlier"});
        for mode in ["off", "on", "read-only"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("context.db");
            cfg.context.enabled = true;
            let mut gateway = spawn_gateway_with_context(cfg.clone(), &path).await;
            let session = format!("mixed-{mode}-{native_first}");
            let post = |gateway: &str, endpoint: &str| {
                reqwest::Client::new()
                    .post(format!("{gateway}/v1/responses{endpoint}"))
                    .bearer_auth("gateway-key")
                    .header("x-session-id", &session)
                    .header("x-openai-internal-codex-responses-lite", "true")
            };
            let mut body =
                json!({"model":"auto/fixture","stream":true,"input":[inv,base,user,old,user]});
            if mode == "read-only" {
                // An archived-only grant must not join the new live declaration.
                let mut old_body = body.clone();
                old_body.as_object_mut().unwrap().remove("stream");
                old_body["input"][0]["tools"][0]["name"] = json!("archived_only");
                let checkpoint: Value = post(&gateway, "/compact")
                    .json(&old_body)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                body["input"] = json!([inv, base, checkpoint["output"][0], user]);
            }
            if mode != "on" {
                cfg.context.enabled = false;
                gateway = spawn_gateway_with_context(cfg.clone(), &path).await;
            }
            seen.lock().unwrap().clear();
            let res = post(&gateway, "").json(&body).send().await.unwrap();
            let status = res.status();
            let response = res.text().await.unwrap();
            assert_eq!(status, StatusCode::OK, "{mode} {native_first}: {response}");
            assert!(response.contains("response.completed"), "{response}");
            let wire = seen.lock().unwrap();
            assert_eq!(wire.len(), 2, "{mode} {native_first}: {wire:?}");
            for (seat, request) in wire.iter().enumerate() {
                let native = (seat == 0) == native_first;
                let top = request["tools"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let grants = request["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|i| i["type"] == "additional_tools")
                    .collect::<Vec<_>>();
                assert_eq!(top.contains(&tool), !native, "{mode} {seat} {request}");
                assert!(
                    !top.iter().any(|t| t["name"] == "archived_only"),
                    "{request}"
                );
                assert_eq!(
                    grants,
                    if native { vec![&inv] } else { vec![] },
                    "{mode} {seat} {request}"
                );
            }
        }
    }
}
