use super::*;

#[tokio::test]
async fn keeps_the_provider_prompt_prefix_append_only_across_turns() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let client = reqwest::Client::new();
    let mut first = responses_request();
    first["prompt_cache_key"] = json!("prefix-cache-session");

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&first)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.unwrap();

    let mut second = first.clone();
    second["input"].as_array_mut().unwrap().extend([
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello openai"}]}),
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"and again"}]}),
    ]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&second)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.unwrap();

    let recorded = requests.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    // The provider only reuses its cache while the earlier prompt is an exact
    // prefix of the next one: same system and tool preamble, and every earlier
    // message unchanged in place. `cache_control` is excluded from that
    // comparison: it is gateway metadata that moves to the newest turn, and the
    // provider hashes the prompt blocks, not the breakpoints.
    assert_eq!(recorded[0]["system"], recorded[1]["system"]);
    assert_eq!(recorded[0]["tools"], recorded[1]["tools"]);
    let earlier = recorded[0]["messages"].as_array().unwrap();
    let current = recorded[1]["messages"].as_array().unwrap();
    assert!(
        current.len() > earlier.len(),
        "second turn did not append messages: {current:?}"
    );
    assert_eq!(
        strip_cache_control(&current[..earlier.len()]),
        strip_cache_control(earlier)
    );
}

/// Copy of `messages` without the `cache_control` markers the gateway injects.
fn strip_cache_control(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let mut message = message.clone();
            if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                for block in blocks {
                    if let Some(object) = block.as_object_mut() {
                        object.remove("cache_control");
                    }
                }
            }
            message
        })
        .collect()
}

#[tokio::test]
async fn custom_tool_loop_marks_commentary_and_final_answer() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ToolThenText).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&responses_request())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut encoded = response.bytes().await.unwrap().to_vec();
    let events = drain_events(&mut encoded);
    let done_items = events
        .iter()
        .filter(|event| event.event.as_deref() == Some("response.output_item.done"))
        .map(|event| serde_json::from_str::<Value>(&event.data).unwrap()["item"].clone())
        .collect::<Vec<_>>();
    let commentary = done_items
        .iter()
        .find(|item| item["type"] == "message")
        .unwrap();
    assert_eq!(commentary["phase"], "commentary");
    let tool_call = done_items
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    let call_id = tool_call["call_id"].as_str().unwrap();

    let mut follow_up = responses_request();
    follow_up["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"check the directory"}]},
        {
            "type":"function_call",
            "call_id":call_id,
            "name":tool_call["name"],
            "arguments":tool_call["arguments"]
        },
        {"type":"function_call_output","call_id":call_id,"output":"/tmp"}
    ]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&follow_up)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut encoded = response.bytes().await.unwrap().to_vec();
    let events = drain_events(&mut encoded);
    let final_answer: Value = serde_json::from_str(
        &events
            .iter()
            .find(|event| {
                event.event.as_deref() == Some("response.output_item.done")
                    && serde_json::from_str::<Value>(&event.data)
                        .ok()
                        .is_some_and(|event| event["item"]["type"] == "message")
            })
            .unwrap()
            .data,
    )
    .unwrap();
    assert_eq!(final_answer["item"]["phase"], "final_answer");
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn context_repeated_question_keeps_the_answer_once_on_retry_and_replay() {
    check_repeated_question(false).await;
}

#[tokio::test]
async fn context_replays_an_assistant_greeting_and_the_parent_answer_once() {
    check_repeated_question(true).await;
}

async fn check_repeated_question(with_greeting: bool) {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("context.db");
    let gateway = spawn_gateway_with_context(config, &path).await;
    let client = reqwest::Client::new();
    let send = |body: &Value| {
        client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("x-session-id", "repeated-question")
            .json(body)
            .send()
    };
    let mut body = responses_request();
    let question = json!({
        "type":"message","role":"user",
        "content":[{"type":"input_text","text":"one more example"}]
    });
    let mut opening = Vec::new();
    if with_greeting {
        opening.push(json!({
            "type":"message","role":"assistant",
            "content":[{"type":"output_text","text":"welcome to the session"}]
        }));
    }
    opening.push(question.clone());
    body["input"] = json!(opening);
    let first = send(&body).await.unwrap().error_for_status().unwrap();
    let mut encoded = first.bytes().await.unwrap().to_vec();
    let completed = drain_events(&mut encoded)
        .into_iter()
        .find(|event| event.event.as_deref() == Some("response.completed"))
        .and_then(|event| serde_json::from_str::<Value>(&event.data).ok())
        .expect("completed response");
    let response = &completed["response"];
    body["previous_response_id"] = response["id"].clone();
    let mut replay = opening;
    replay.extend(response["output"].as_array().unwrap().iter().cloned());
    replay.push(question.clone());
    let detail = json!({"type":"message","role":"user","content":"show the tradeoffs"});
    let connection = rusqlite::Connection::open(path).unwrap();
    // Each turn names the same parent. Retrying a shorter delta must trim its
    // old tail, and replaying the answer must not append it again.
    for (input, with_detail) in [
        (json!([question, detail]), true),
        (json!([question]), false),
        (json!("one more example"), false),
        (Value::Array(replay), false),
    ] {
        body["input"] = input;
        let reply = send(&body).await.unwrap().error_for_status().unwrap();
        reply.bytes().await.unwrap();
        let recorded = requests.lock().unwrap();
        let current = recorded.last().unwrap();
        assert_eq!(current["system"], recorded[0]["system"]);
        assert_eq!(current["tools"], recorded[0]["tools"]);
        let history = current["messages"].to_string();
        assert_eq!(history.matches("one more example").count(), 2, "{history}");
        assert_eq!(history.matches("hello codex").count(), 1, "{history}");
        assert_eq!(
            history.matches("welcome to the session").count(),
            usize::from(with_greeting),
            "{history}"
        );
        assert_eq!(
            history.matches("show the tradeoffs").count(),
            usize::from(with_detail),
            "{history}"
        );
        let roles: String = connection
            .query_row(
                "SELECT group_concat(m.body_kind, ',' ORDER BY h.position)
                 FROM history h JOIN messages m USING (session_key, reference)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let expected = if with_detail {
            "user,assistant,user,user"
        } else {
            "user,assistant,user"
        };
        let greeting = if with_greeting { "assistant," } else { "" };
        assert_eq!(roles, format!("{greeting}{expected}"));
    }
    assert_eq!(requests.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn context_status_round_is_hidden_from_the_client() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextStatusThenText).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-status")
        .json(&responses_request())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();
    assert!(stream.contains("hello codex"), "missing answer: {stream}");
    assert!(
        !stream.contains("mixin_context"),
        "internal tool leaked to the client: {stream}"
    );

    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "context round count: {recorded:?}");
    let tools = recorded[0]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 5);
    assert!(tools.iter().any(|tool| tool["name"] == "exec_command"));
    for name in [
        "mixin_context_compress",
        "mixin_context_decompress",
        "mixin_context_search",
        "mixin_context_status",
    ] {
        assert!(
            tools.iter().any(|tool| tool["name"] == name),
            "missing internal tool {name}"
        );
    }
    assert!(recorded[0].to_string().contains("<context_management>"));
    let follow_up = recorded[1]["messages"].to_string();
    assert!(follow_up.contains("mixin_context_status"), "{follow_up}");
    assert!(follow_up.contains("revision"), "{follow_up}");
    assert!(database_path.exists(), "context database was not created");
}

/// Guidance-only is the ablation arm that keeps the compression advice while
/// leaving the model without the compression tools, so the archived history
/// stays exactly as the client sent it.
#[tokio::test]
async fn context_guidance_only_round_leaves_the_archive_alone() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    config.context.guidance_only = true;
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-guidance")
        .json(&responses_request())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();
    assert!(stream.contains("hello codex"), "missing answer: {stream}");

    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1, "guidance-only round count: {recorded:?}");
    let tools = recorded[0]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "exec_command");
    assert!(recorded[0].to_string().contains("<context_management>"));
}

#[tokio::test]
async fn context_compression_round_rewrites_the_upstream_view() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextCompressThenText).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    config.context.protected_messages = 1;
    config.context.protected_tokens = 1;
    configure_baidu_policy(&mut config);
    config.thinking_mode = ThinkingMode::Auto;
    config.providers[0].cached_models[0].supports_thinking = Some(true);
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;

    let mut body = responses_request();
    body["input"] = json!([
        {"type":"message","role":"developer","content":[{"type":"input_text","text":"dev rules"}]},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"explore two ideas"}]},
        {
            "type":"message",
            "role":"assistant",
            "content":[{"type":"output_text","text":format!("alpha {}", "word ".repeat(400))}]
        },
        {
            "type":"message",
            "role":"assistant",
            "content":[{"type":"output_text","text":format!("beta {}", "word ".repeat(400))}]
        },
        {"type":"configuration_update","reasoning":{"effort":"high"}},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}
    ]);
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-compress")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();
    assert!(stream.contains("hello codex"), "missing answer: {stream}");
    assert!(
        !stream.contains("<context_summary"),
        "summary leaked to the client: {stream}"
    );

    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "context round count: {recorded:?}");
    for request in &recorded {
        assert_eq!(request["output_config"]["effort"], "high");
    }
    let compressed = recorded[1]["messages"].to_string();
    assert!(compressed.contains("<context_summary"), "{compressed}");
    assert!(
        compressed.contains("alpha and beta explored two ideas"),
        "{compressed}"
    );
    assert!(
        !compressed.contains("alpha word"),
        "original messages were not replaced: {compressed}"
    );
    let blocks = recorded[1]["messages"][0]["content"]
        .as_array()
        .expect("merged user turn");
    assert_eq!(blocks.len(), 3);
    assert!(blocks[1]["text"].as_str().unwrap().contains("tier=\"1\""));
    let tool_result = recorded[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .find(|block| block["type"] == "tool_result")
        .expect("hidden tool result");
    let result: Value =
        serde_json::from_str(tool_result["content"].as_str().unwrap()).expect("tool result json");
    assert_eq!(result["ok"], true);
    assert_eq!(result["block_id"], "b1");
    assert_eq!(result["revision"], 1);
}

#[tokio::test]
async fn context_repeated_compress_failure_stops_early() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextInvalidCompress).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let gateway_url = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-repeated-failure")
        .json(&responses_request())
        .send()
        .await
        .unwrap();
    let stream = response.text().await.unwrap();
    assert!(stream.contains("response.completed"), "{stream}");
    assert!(!stream.contains("response.failed"), "{stream}");
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn context_thinking_normalization_survives_compress_and_client_tool_replay() {
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = Arc::clone(&requests);
    let mut payloads = Vec::new();
    for (round, name, arguments) in [
        (
            0,
            "mixin_context_compress",
            json!({
                "ranges":[{"start":"m000003","end":"m000004"}],
                "topic":"exploration", "summary":"alpha and beta explored two ideas"
            }),
        ),
        (1, "exec_command", json!({"cmd":"pwd"})),
    ] {
        let mut encoded = text_then_tool_sse(name, arguments).into_bytes();
        let mut events: Vec<Value> = drain_events(&mut encoded)
            .into_iter()
            .map(|event| serde_json::from_str(&event.data).unwrap())
            .collect();
        for event in &mut events {
            if let Some(index) = event.get_mut("index") {
                *index = json!(index.as_u64().unwrap() + 1);
            }
            if event["content_block"]["type"] == "tool_use" {
                event["content_block"]["id"] = json!(format!("call_{round}"));
            }
        }
        events.splice(1..1, [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":format!("thought {round}")}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":format!("signature-{round}")}}),
            json!({"type":"content_block_stop","index":0}),
        ]);
        payloads.push(
            events
                .into_iter()
                .map(|event| {
                    format!(
                        "event: {}\ndata: {event}\n\n",
                        event["type"].as_str().unwrap()
                    )
                })
                .collect::<String>(),
        );
    }
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let captured = Arc::clone(&captured);
            let payloads = payloads.clone();
            async move {
                let index = {
                    let mut requests = captured.lock().unwrap();
                    let index = requests.len();
                    requests.push(body);
                    index
                };
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(
                        payloads.get(index).cloned().unwrap_or_else(text_sse),
                    ))
                    .unwrap()
            }
        }),
    ))
    .await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    config.context.protected_messages = 1;
    config.context.protected_tokens = 1;
    let database = tempfile::tempdir().unwrap();
    let path = database.path().join("context.db");
    let gateway = spawn_gateway_with_context(config, &path).await;
    let client = reqwest::Client::new();
    let mut body = responses_request();
    body["input"] = json!([
        {"type":"message","role":"developer","content":"dev rules"},
        {"type":"message","role":"user","content":"explore two ideas"},
        {"type":"message","role":"assistant","content":format!("alpha {}", "word ".repeat(400))},
        {"type":"message","role":"assistant","content":format!("beta {}", "word ".repeat(400))},
        {"type":"message","role":"user","content":"continue"}
    ]);
    let response = client
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thinking-compress")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut encoded = response.bytes().await.unwrap().to_vec();
    let completed: Value = drain_events(&mut encoded)
        .into_iter()
        .find(|event| event.event.as_deref() == Some("response.completed"))
        .map(|event| serde_json::from_str(&event.data).unwrap())
        .unwrap();
    assert!(!completed.to_string().contains("mixin_context_compress"));
    let output = completed["response"]["output"].as_array().unwrap();
    assert_eq!(
        output
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .count(),
        2
    );
    body["previous_response_id"] = completed["response"]["id"].clone();
    body["input"] =
        json!([{"type":"function_call_output","call_id":"call_1","output":"/workspace"}]);
    let response = client
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thinking-compress")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.text().await.unwrap();
    assert!(
        stream.contains("response.completed") && !stream.contains("response.failed"),
        "{stream}"
    );

    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 3);
    assert!(
        recorded[1]
            .to_string()
            .contains("alpha and beta explored two ideas")
    );
    let messages = recorded[2]["messages"].as_array().unwrap();
    let assistant = messages
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    assert_eq!(
        assistant["content"],
        json!([
            {"type":"thinking","thinking":"thought 0","signature":"signature-0"},
            {"type":"thinking","thinking":"thought 1","signature":"signature-1"},
            {"type":"text","text":"checking"}, {"type":"text","text":"checking"},
            {"type":"tool_use","id":"call_1","name":"exec_command","input":{"cmd":"pwd"}}
        ])
    );
    assert!(recorded[2].to_string().contains("/workspace"));
    assert!(
        !recorded[2]["messages"]
            .to_string()
            .contains("mixin_context_compress")
    );
}

#[tokio::test]
async fn context_thinking_normalization_repairs_reopened_legacy_archives() {
    for enabled in [true, false] {
        let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
        let mut config = test_config(upstream.clone());
        config.context.enabled = true;
        let database = tempfile::tempdir().unwrap();
        let path = database.path().join("context.db");
        let gateway = spawn_gateway_with_context(config, &path).await;
        let first = json!({"type":"thinking","thinking":"old first","signature":"old-signature-1"});
        let last = json!({"type":"thinking","thinking":"old last","signature":"old-signature-2"});
        // Persist the pre-fix archive shape without calling the converter.
        let legacy = json!([
            {"type":"message","role":"user","content":"old request"},
            {"type":"reasoning","encrypted_content":format!("codex-mixin:anthropic-thinking:v1:{first}")},
            {"type":"message","role":"assistant","content":"before hidden compress"},
            {"type":"reasoning","encrypted_content":format!("codex-mixin:anthropic-thinking:v1:{last}")},
            {"type":"message","role":"assistant","content":"old answer"}
        ]);
        let response = reqwest::Client::new()
            .post(format!("{gateway}/v1/responses/compact"))
            .bearer_auth("gateway-key")
            .header("x-session-id", "legacy-thinking")
            .json(&json!({"model":"DeepSeek-V4-Flash-custom","input":legacy}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let checkpoint: Value = response.json().await.unwrap();
        assert!(requests.lock().unwrap().is_empty());
        let mut config = test_config(upstream);
        config.context.enabled = enabled;
        let reopened = spawn_gateway_with_context(config, &path).await;
        let response = replay_context_checkpoint(
            &reopened,
            "legacy-thinking",
            checkpoint["output"][0]["encrypted_content"]
                .as_str()
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let stream = response.text().await.unwrap();
        assert!(
            stream.contains("response.completed") && !stream.contains("response.failed"),
            "{stream}"
        );
        let captured = requests.lock().unwrap().clone();
        assert_eq!(captured.len(), 1);
        let assistant = captured[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "assistant")
            .unwrap();
        assert_eq!(
            assistant["content"],
            json!([
                first, last,
                {"type":"text","text":"before hidden compress"},
                {"type":"text","text":"old answer"}
            ])
        );
        let db = rusqlite::Connection::open(&path).unwrap();
        let archived: Vec<Value> = db.prepare("SELECT m.item_json FROM history h JOIN messages m ON m.session_key=h.session_key AND m.reference=h.reference ORDER BY h.position")
            .unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap()
            .map(|row| serde_json::from_str(&row.unwrap()).unwrap()).collect();
        assert_eq!(
            &archived[..legacy.as_array().unwrap().len()],
            legacy.as_array().unwrap()
        );
    }
}

#[tokio::test]
async fn context_internal_rounds_are_bounded() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextStatusOnly).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    config.context.max_internal_rounds = 1;
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-bounded")
        .json(&responses_request())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut encoded = response.bytes().await.unwrap().to_vec();
    let events = drain_events(&mut encoded);
    assert!(
        !events
            .iter()
            .any(|event| event.event.as_deref() == Some("response.failed"))
    );
    let completed: Vec<_> = events
        .iter()
        .filter(|event| event.event.as_deref() == Some("response.completed"))
        .collect();
    assert_eq!(completed.len(), 1, "{events:?}");
    let payload: Value = serde_json::from_str(&completed[0].data).unwrap();
    assert_eq!(payload["response"]["status"], "completed");
    assert_eq!(payload["response"]["output"], json!([]));
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn context_mixed_tools_hand_back_client_calls_only() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextMixedToolsThenText).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;
    let client = reqwest::Client::new();
    let user = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"check the status and list files"}]});
    let mut request = responses_request();
    request["input"] = json!([user.clone()]);

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-mixed")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut encoded = response.bytes().await.unwrap().to_vec();
    let first = String::from_utf8_lossy(&encoded).to_string();
    let events = drain_events(&mut encoded);
    let call = events
        .iter()
        .find_map(|event| {
            let payload: Value = serde_json::from_str(&event.data).ok()?;
            payload
                .get("item")
                .filter(|item| item["name"] == "exec_command")
                .cloned()
        })
        .expect("client call item");
    assert_eq!(call["type"], "function_call");
    assert!(
        !first.contains("mixin_context"),
        "internal tool leaked: {first}"
    );
    assert!(
        first.contains("exec_command"),
        "client call missing: {first}"
    );
    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "model must stop at the hand-back"
    );

    let mut follow_up = request.clone();
    follow_up["input"] = json!([
        user,
        call.clone(),
        {"type":"function_call_output","call_id": call["call_id"], "output": "/tmp/workspace"},
    ]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-mixed")
        .json(&follow_up)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();
    assert!(stream.contains("hello codex"), "missing answer: {stream}");
    assert!(
        !stream.contains("mixin_context"),
        "internal tool leaked: {stream}"
    );

    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "round count: {recorded:?}");
    let resumed = recorded[1]["messages"].to_string();
    assert!(
        resumed.contains("/tmp/workspace"),
        "client result was lost: {resumed}"
    );
}

#[tokio::test]
async fn context_expands_a_chained_request_from_the_archive() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextStatusThenText).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;
    let client = reqwest::Client::new();

    let mut first = responses_request();
    first["input"] = json!([{
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": "distinctive opening request"}]
    }]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-chained")
        .json(&first)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut encoded = response.bytes().await.unwrap().to_vec();
    let events = drain_events(&mut encoded);
    let response_id = events
        .iter()
        .find(|event| event.event.as_deref() == Some("response.completed"))
        .and_then(|event| serde_json::from_str::<Value>(&event.data).ok())
        .and_then(|payload| payload["response"]["id"].as_str().map(str::to_owned))
        .expect("completed response id");
    assert!(!response_id.is_empty());

    // The follow-up carries only the delta and the response id, so the gateway
    // has to rebuild the full input from its own archive.
    let mut chained = responses_request();
    chained["previous_response_id"] = json!(response_id);
    chained["input"] = json!([{
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": "next question"}]
    }]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-chained")
        .json(&chained)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();
    assert!(stream.contains("hello codex"), "missing answer: {stream}");

    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 4, "round count: {recorded:?}");
    let expanded = recorded[2]["messages"].to_string();
    assert!(
        expanded.contains("distinctive opening request"),
        "archived history was lost: {expanded}"
    );
    assert!(expanded.contains("next question"), "{expanded}");

    // Without an archive the gateway must fail loudly instead of silently
    // dropping the conversation.
    let mut unknown = responses_request();
    unknown["previous_response_id"] = json!("resp_unknown");
    unknown["input"] = json!([]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-chained")
        .json(&unknown)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.text().await.unwrap();
    assert!(body.contains("unknown response id"), "{body}");
}

#[tokio::test]
async fn context_missing_response_rejects_deltas_but_accepts_client_history() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("context.db");
    let gateway = spawn_gateway_with_context(config, &path).await;
    let session = "context-missing-response";
    let checkpoint = request_context_checkpoint(&gateway, session).await;
    let client = reqwest::Client::new();
    let send = |endpoint: &str, input: Value| {
        client
            .post(format!("{gateway}/v1/{endpoint}"))
            .bearer_auth("gateway-key")
            .header("x-session-id", session)
            .json(&json!({
                "model": "DeepSeek-V4-Flash-custom", "stream": endpoint == "responses",
                "previous_response_id": "resp_missing", "input": input
            }))
            .send()
    };
    let opening = json!({
        "type":"message","role":"user",
        "content":[{"type":"input_text","text":"distinctive opening request"}]
    });
    let next = json!({"type":"message","role":"user","content":"follow up"});
    let answer = json!({"type":"message","role":"assistant","content":"the first answer"});
    let result = json!({"type":"function_call_output","call_id":"call_1","output":"ok"});
    let connection = rusqlite::Connection::open(&path).unwrap();
    // Equal counts could hide a replaced history entry or response mapping.
    let archive = || {
        [
            "SELECT * FROM history ORDER BY session_key, position",
            "SELECT * FROM responses ORDER BY session_key, response_id",
            "SELECT * FROM messages ORDER BY session_key, reference",
        ]
        .map(|query| {
            let mut statement = connection.prepare(query).unwrap();
            let columns = statement.column_count();
            statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|col| row.get::<_, rusqlite::types::Value>(col))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        })
    };
    let original = archive();
    assert_eq!(original.each_ref().map(Vec::len), [3, 1, 3]);
    for endpoint in ["responses", "responses/compact"] {
        for input in [
            json!("follow up"),
            json!([next]),
            json!([result]),
            json!([opening, next]),
            json!([answer, next]),
            json!([
                {"type":"function_call","call_id":"call_1","name":"read","arguments":"{}"},
                result
            ]),
            // A later exchange is still a suffix even when it starts with a user.
            json!([{"role":"user","content":"second question"}, answer, next]),
        ] {
            let response = send(endpoint, input).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{endpoint}");
            let error = response.text().await.unwrap();
            assert!(error.contains("unknown response id"), "{error}");
            assert_eq!(archive(), original, "{endpoint} changed the archive");
        }
    }
    assert!(requests.lock().unwrap().is_empty());
    let replay = replay_context_checkpoint(&gateway, session, &checkpoint).await;
    replay.error_for_status().unwrap().bytes().await.unwrap();
    assert!(
        requests.lock().unwrap()[0]["messages"]
            .to_string()
            .contains("the first answer")
    );

    let history = json!([
        {"role":"user","content":"distinctive opening request"},
        {"role":"assistant","content":"client answer"},
        next
    ]);
    let response = send("responses", history).await.unwrap();
    response.error_for_status().unwrap().bytes().await.unwrap();
    let recorded = requests.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    let history = recorded[1]["messages"].to_string();
    for text in ["distinctive opening request", "client answer", "follow up"] {
        assert_eq!(history.matches(text).count(), 1, "{history}");
    }
    assert!(!history.contains("the first answer"), "{history}");
}

#[tokio::test]
async fn context_missing_response_accepts_a_verified_assistant_greeting() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("context.db");
    let gateway = spawn_gateway_with_context(config, &path).await;
    let client = reqwest::Client::new();
    let send = |endpoint: &str, input: Value, chained: bool| {
        let mut body = json!({
            "model":"DeepSeek-V4-Flash-custom", "stream":endpoint == "responses", "input":input
        });
        if chained {
            body["previous_response_id"] = json!("resp_missing");
        }
        client
            .post(format!("{gateway}/v1/{endpoint}"))
            .bearer_auth("gateway-key")
            .header("x-session-id", "context-greeting")
            .json(&body)
            .send()
    };
    let greeting = json!({"type":"message","role":"assistant","content":"welcome back"});
    let opening = json!({"type":"message","role":"user","content":"first question"});
    let answer = json!({"type":"message","role":"assistant","content":"first answer"});
    let next = json!({"type":"message","role":"user","content":"next question"});
    let initial = send("responses/compact", json!([greeting, opening]), false)
        .await
        .unwrap();
    initial.error_for_status().unwrap().bytes().await.unwrap();
    for endpoint in ["responses/compact", "responses"] {
        for input in [
            json!([answer, next]),
            json!([answer, opening, answer, next]),
            json!([greeting, opening, next]),
        ] {
            let rejected = send(endpoint, input, true).await.unwrap();
            assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        }
        let replay = send(endpoint, json!([greeting, opening, answer, next]), true)
            .await
            .unwrap();
        let status = replay.status();
        let body = replay.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{endpoint}: {body}");
        assert!(
            body.contains(if endpoint == "responses" {
                "response.completed"
            } else {
                "encrypted_content"
            }),
            "{body}"
        );
    }
    let recorded = requests.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    let view = recorded[0]["messages"].to_string();
    for text in [
        "welcome back",
        "first question",
        "first answer",
        "next question",
    ] {
        assert_eq!(view.matches(text).count(), 1, "{view}");
    }
    let connection = rusqlite::Connection::open(path).unwrap();
    let count: usize = connection
        .query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 4);
}

#[tokio::test]
async fn context_chained_request_continues_after_expired_compressed_bodies() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextCompressThenText).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    config.context.protected_messages = 1;
    config.context.protected_tokens = 1;
    configure_baidu_policy(&mut config);
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;
    let client = reqwest::Client::new();

    let mut first = responses_request();
    first["input"] = json!([
        {"type":"message","role":"developer","content":[{"type":"input_text","text":"dev rules"}]},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"explore two ideas"}]},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":format!("alpha {}", "word ".repeat(400))}]},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":format!("beta {}", "word ".repeat(400))}]},
        {"type":"configuration_update","reasoning":{"effort":"high"}},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}
    ]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-retention")
        .json(&first)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut encoded = response.bytes().await.unwrap().to_vec();
    let completed = drain_events(&mut encoded)
        .into_iter()
        .find(|event| event.event.as_deref() == Some("response.completed"))
        .and_then(|event| serde_json::from_str::<Value>(&event.data).ok())
        .expect("completed response event");
    let response_id = completed["response"]["id"].as_str().expect("response id");

    // Lossless maintenance must keep even idle histories and preserve exact
    // JSON bodies while moving their storage to compressed SQLite BLOBs.
    let connection = rusqlite::Connection::open(&database_path).unwrap();
    let legacy_body = serde_json::to_string(&first["input"][2]).unwrap();
    connection
        .execute(
            "UPDATE messages SET item_json = ?1, body_codec = 0, body_bytes = 0,
        body_checksum = NULL, body_kind = NULL WHERE reference = 'm000003'",
            [&legacy_body],
        )
        .unwrap();
    let legacy_reply = format!("{}{}", " ".repeat(512), completed["response"]["output"]);
    connection
        .execute(
            "UPDATE responses SET output_json = ?1, body_codec = 0, body_bytes = 0,
        body_checksum = NULL",
            [&legacy_reply],
        )
        .unwrap();
    // A fork can leave old messages without live references. They remain history.
    connection.execute("INSERT INTO messages(session_key, reference, fingerprint, item_json, created_at)
        SELECT session_key, 'm999999', fingerprint, item_json, created_at FROM messages WHERE reference = 'm000003'", []).unwrap();
    connection
        .execute(
            "UPDATE sessions SET updated_at = unixepoch() - 40 * 86400",
            [],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE messages SET created_at = unixepoch() - 40 * 86400",
            [],
        )
        .unwrap();
    let original_count: i64 = connection
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    connection.execute_batch("BEGIN").unwrap();
    let _: i64 = connection
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    let pinned_reader = connection;
    let maintained = common::cli(database.path())
        .env("CODEX_MIXIN_CONTEXT_DB", &database_path)
        .args([
            "context",
            "maintain",
            "--batches",
            "100",
            "--compact",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        maintained.status.success(),
        "lossless maintenance failed: {}",
        String::from_utf8_lossy(&maintained.stderr)
    );
    let pinned_report: Value = serde_json::from_slice(&maintained.stdout).unwrap();
    assert!(
        pinned_report["wal"]["log_pages"].as_i64().unwrap()
            > pinned_report["wal"]["checkpointed_pages"].as_i64().unwrap(),
        "maintenance must report a reader-pinned WAL without deleting it"
    );
    pinned_reader.execute_batch("COMMIT").unwrap();
    drop(pinned_reader);
    let connection = rusqlite::Connection::open(&database_path).unwrap();
    let after_count: i64 = connection
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        after_count, original_count,
        "maintenance must retain idle history"
    );
    let compressed: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE body_codec = 1 AND typeof(item_json) = 'blob'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        compressed > 0,
        "large original bodies must use lossless compression"
    );
    let replies: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM responses WHERE body_codec = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        replies > 0,
        "completed replies also need lossless compression"
    );
    assert!(
        std::fs::read_dir(database.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".bak")
        }),
        "in-place migration must not create a whole-database backup"
    );
    let integrity: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let maintenance: Value = serde_json::from_slice(&maintained.stdout).unwrap();
    assert_eq!(maintenance["missing_messages"], 0);
    let preserved_session: String = connection
        .query_row("SELECT session_key FROM sessions LIMIT 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    drop(connection);
    let exported = common::cli(database.path())
        .env("CODEX_MIXIN_CONTEXT_DB", &database_path)
        .args(["context", "export", "--session", &preserved_session])
        .output()
        .unwrap();
    assert!(
        exported.status.success(),
        "compressed export failed: {}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let exported: Value = serde_json::from_slice(&exported.stdout).unwrap();
    for (actual, expected) in exported["history"]
        .as_array()
        .unwrap()
        .iter()
        .zip(first["input"].as_array().unwrap())
    {
        assert_eq!(
            &actual["item"], expected,
            "lossless export must match original input"
        );
    }

    let engine = codex_mixin::context::ContextEngine::open(
        codex_mixin::config::ContextSettings {
            enabled: true,
            protected_messages: 1,
            protected_tokens: 1,
            ..Default::default()
        },
        &database_path,
    )
    .unwrap();
    let revision = engine
        .status(&preserved_session, 100_000, true)
        .unwrap()
        .revision;
    let search = engine
        .execute_tool(
            &preserved_session,
            revision,
            "mixin_context_search",
            &json!({"query":"alpha word","limit":20}),
            100_000,
        )
        .unwrap();
    let search: Value = serde_json::from_str(&search.content).unwrap();
    assert_eq!(search["complete"], true);
    assert!(
        search["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["reference"] == "m000003"),
        "search must decode compressed originals"
    );
    let block = &exported["blocks"][0];
    let compressed_tokens = engine
        .status(&preserved_session, 100_000, true)
        .unwrap()
        .estimated_view_tokens;
    let restored = engine
        .execute_tool(
            &preserved_session,
            revision,
            "mixin_context_decompress",
            &json!({"block_id":block["id"],"apply":true}),
            100_000,
        )
        .unwrap();
    let restored_status = engine.status(&preserved_session, 100_000, true).unwrap();
    assert!(
        restored_status.estimated_view_tokens > compressed_tokens,
        "decompression must restore original text from compressed SQLite bodies"
    );
    let refs: Value = serde_json::from_str(block["direct_refs"].as_str().unwrap()).unwrap();
    engine.execute_tool(&preserved_session, restored.revision, "mixin_context_compress",
        &json!({"ranges":[{"start":refs[0]["reference"],"end":refs.as_array().unwrap().last().unwrap()["reference"]}],
            "topic":block["topic"],"summary":block["summary"]}), 100_000).unwrap();
    drop(engine);
    let connection = rusqlite::Connection::open(&database_path).unwrap();
    let checksum: Vec<u8> = connection
        .query_row(
            "SELECT body_checksum FROM messages WHERE reference = 'm000003'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    connection
        .execute(
            "UPDATE messages SET body_checksum = X'00' WHERE reference = 'm000003'",
            [],
        )
        .unwrap();
    let corrupt = common::cli(database.path())
        .env("CODEX_MIXIN_CONTEXT_DB", &database_path)
        .args(["context", "export", "--session", &preserved_session])
        .output()
        .unwrap();
    assert!(
        !corrupt.status.success(),
        "corrupt stored body must not be presented as valid history"
    );
    assert!(String::from_utf8_lossy(&corrupt.stderr).contains("checksum mismatch"));
    connection
        .execute(
            "UPDATE messages SET body_checksum = ?1 WHERE reference = 'm000003'",
            [checksum],
        )
        .unwrap();
    drop(connection);

    // The test database is isolated. Tombstone only bodies covered by the
    // current compressed view to reproduce data lost by the old retention worker.
    let connection = rusqlite::Connection::open(&database_path).unwrap();
    let session_key: String = connection
        .query_row(
            "SELECT session_key FROM sessions ORDER BY updated_at DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let expired = connection
        .execute(
            "UPDATE messages SET item_json = '', expired_at = unixepoch()
             WHERE session_key = ?1 AND item_json <> ''
               AND EXISTS (
                   SELECT 1 FROM segments s JOIN blocks b
                     ON b.session_key = s.session_key AND b.block_id = s.reference
                   WHERE s.session_key = messages.session_key
                     AND s.revision = (SELECT revision FROM sessions WHERE session_key = ?1)
                     AND s.kind = 'block'
                     AND EXISTS (SELECT 1 FROM json_each(b.full_refs) r WHERE r.value = messages.reference)
               )
               AND NOT EXISTS (
                   SELECT 1 FROM segments s WHERE s.session_key = messages.session_key
                     AND s.revision = (SELECT revision FROM sessions WHERE session_key = ?1)
                     AND s.kind = 'message' AND s.reference = messages.reference
               )",
            [&session_key],
        )
        .unwrap();
    assert!(
        expired > 0,
        "the current compressed block should cover old bodies"
    );
    drop(connection);

    let metadata = common::cli(database.path())
        .env("CODEX_MIXIN_CONTEXT_DB", &database_path)
        .args(["context", "export", "--compact", "--session", &session_key])
        .output()
        .unwrap();
    assert!(
        metadata.status.success(),
        "console metadata must survive retention: {}",
        String::from_utf8_lossy(&metadata.stderr)
    );
    let metadata: Value = serde_json::from_slice(&metadata.stdout).unwrap();
    assert!(
        metadata["history"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["expired"] == true)
    );

    let mut chained = responses_request();
    chained["previous_response_id"] = json!(response_id);
    chained["input"] = json!([{
        "type":"message",
        "role":"user",
        "content":[{"type":"input_text","text":"question after expiration"}]
    }]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-retention")
        .json(&chained)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();
    assert!(stream.contains("hello codex"), "missing answer: {stream}");

    let recorded = requests.lock().unwrap().clone();
    assert!(
        recorded.len() >= 3,
        "continuation did not reach upstream: {recorded:?}"
    );
    let continued = recorded.last().unwrap()["messages"].to_string();
    assert!(
        continued.contains("alpha and beta explored two ideas"),
        "{continued}"
    );
    assert!(
        continued.contains("question after expiration"),
        "{continued}"
    );
    assert!(
        !continued.contains("alpha word"),
        "expired raw body leaked: {continued}"
    );

    // Editing the second half of a compressed block restores its unchanged
    // prefix from the full replay, including a previously expired original.
    let mut forked = first;
    forked["input"][3]["content"][0]["text"] = json!("revised beta answer");
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-retention")
        .json(&forked)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.text().await.unwrap();
    assert!(
        stream.contains("hello codex"),
        "full replay failed: {stream}"
    );

    // Reproduce the persisted state left by the old fork path, including an
    // expired first user message used by the console's title fallback.
    let connection = rusqlite::Connection::open(&database_path).unwrap();
    connection
        .execute(
            "UPDATE messages SET item_json = '', expired_at = unixepoch()
         WHERE session_key = ?1 AND reference IN ('m000002', 'm000003')",
            [&session_key],
        )
        .unwrap();
    drop(connection);
    let stats = common::cli(database.path())
        .env("CODEX_MIXIN_CONTEXT_DB", &database_path)
        .args(["context", "stats", "--json"])
        .output()
        .unwrap();
    assert!(
        stats.status.success(),
        "console statistics must survive expired originals: {}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let stats: Value = serde_json::from_slice(&stats.stdout).unwrap();
    assert_eq!(stats["sessions"][0]["expired_messages"], 2);
    let status = common::cli(database.path())
        .env("CODEX_MIXIN_CONTEXT_DB", &database_path)
        .args(["context", "status", "--session", &session_key, "--json"])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "session status must survive expired originals: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["expired_messages"], 2);

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-context-retention")
        .json(&forked)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.text().await.unwrap();
    assert!(
        stream.contains("hello codex"),
        "unchanged replay failed: {stream}"
    );
}

pub(crate) async fn request_context_checkpoint(gateway_url: &str, session: &str) -> String {
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .header("x-session-id", session)
        .json(&json!({
            "model": "DeepSeek-V4-Flash-custom",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"distinctive opening request"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"the first answer"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"second question"}]}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["output"][0]["type"], "compaction");
    body["output"][0]["encrypted_content"]
        .as_str()
        .expect("checkpoint token")
        .to_owned()
}

async fn replay_context_checkpoint(
    gateway_url: &str,
    session: &str,
    token: &str,
) -> reqwest::Response {
    let mut follow_up = responses_request();
    follow_up["input"] = json!([
        {"type": "compaction", "encrypted_content": token},
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next question"}]}
    ]);
    reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", session)
        .json(&follow_up)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn context_checkpoint_replaces_local_compaction() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextStatusThenText).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    config.gateway_client_keys.claude_desktop = Some("desktop-key".to_owned());
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config.clone(), &database_path).await;
    let session = "thread-context-checkpoint";

    let client = reqwest::Client::new();
    let response = client
        .post(format!("{gateway_url}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .header("thread-id", session)
        .json(&json!({
            "model": "DeepSeek-V4-Flash-custom",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"distinctive opening request"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"the first answer"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"second question"}]}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let compacted: Value = response.json().await.unwrap();
    let token = compacted["output"][0]["encrypted_content"]
        .as_str()
        .unwrap();
    assert!(token.starts_with("codex-mixin:context:v2:"), "{token}");
    assert!(
        requests.lock().unwrap().is_empty(),
        "a local checkpoint must not call a model"
    );

    // HTTP and WebSocket clients put parent affinity in different locations.
    // A fresh child must not replace the parent's checkpoint-backed archive.
    for (metadata_parent, inherited) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let mut child = responses_request();
        child.as_object_mut().unwrap().remove("instructions");
        child["input"] = json!([
            {"type":"message","role":"user","content":[{"type":"input_text","text":"independent child request"}]}
        ]);
        if inherited {
            child["input"]
                .as_array_mut()
                .unwrap()
                .insert(0, json!({"type":"compaction","encrypted_content":token}));
        }
        let mut request = client
            .post(format!("{gateway_url}/v1/responses"))
            .bearer_auth("gateway-key")
            .header(
                "thread-id",
                format!("checkpoint-child-{metadata_parent}-{inherited}"),
            );
        if metadata_parent {
            child["client_metadata"] = json!({"x-codex-parent-thread-id": session});
        } else {
            request = request.header("x-codex-parent-thread-id", session);
        }
        let response = request.json(&child).send().await.unwrap();
        let status = response.status();
        let stream = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "child failed: {stream}");
        if inherited {
            assert!(
                requests.lock().unwrap().last().unwrap()["messages"]
                    .to_string()
                    .contains("distinctive opening request"),
                "child lost the inherited archive"
            );
        }
    }

    let mut follow_up = responses_request();
    follow_up["input"] = json!([
        {"type":"compaction","encrypted_content":token},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"next question"}]}
    ]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("thread-id", session)
        .json(&follow_up)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let stream = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();
    assert_eq!(status, StatusCode::OK, "checkpoint replay failed: {stream}");
    assert!(stream.contains("hello codex"), "missing answer: {stream}");

    let recorded = requests.lock().unwrap().clone();
    assert!(
        !recorded.last().unwrap()["messages"]
            .to_string()
            .contains("independent child request"),
        "child history contaminated the parent"
    );
    assert!(
        !recorded.is_empty(),
        "the follow-up must reach the provider"
    );
    let replay = Value::Array(
        recorded
            .iter()
            .map(|request| request["messages"].clone())
            .collect(),
    )
    .to_string();
    assert!(
        replay.contains("distinctive opening request"),
        "archived history was lost: {replay}"
    );
    assert!(replay.contains("second question"), "{replay}");
    assert!(replay.contains("next question"), "{replay}");
    assert!(
        !replay.contains("codex-mixin:context:v2:"),
        "a local checkpoint reached the provider: {replay}"
    );

    // A Desktop fork has a separate thread ID and no parent hint.
    let thread = "checkpoint-desktop-fork";
    let mut child = responses_request();
    child["input"] = json!([
        {"type":"compaction","encrypted_content":token},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"first Desktop fork question"}]}
    ]);
    let foreign = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("desktop-key")
        .header("thread-id", thread)
        .json(&child)
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), StatusCode::BAD_REQUEST);
    assert!(
        foreign
            .text()
            .await
            .unwrap()
            .contains("another context client")
    );

    let mut request = format!(
        "{}/v1/responses",
        gateway_url.replacen("http://", "ws://", 1)
    )
    .into_client_request()
    .unwrap();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    request
        .headers_mut()
        .insert("thread-id", thread.parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    child["type"] = json!("response.create");
    socket
        .send(WsMessage::Text(child.to_string().into()))
        .await
        .unwrap();
    let frames = tokio::time::timeout(WS_RESPONSE_TIMEOUT, websocket_response_frames(&mut socket))
        .await
        .expect("Desktop fork WebSocket timed out")
        .join("\n");
    assert!(frames.contains("response.completed"), "{frames}");
    drop(socket);

    // Reopen the archive with the engine disabled. Desktop can still resend
    // the inherited checkpoint until it compacts the child conversation.
    config.context.enabled = false;
    let reopened = spawn_gateway_with_context(config, &database_path).await;
    child.as_object_mut().unwrap().remove("type");
    child["input"].as_array_mut().unwrap().push(json!({
        "type":"message","role":"user","content":[{"type":"input_text","text":"second Desktop fork question"}]
    }));
    let response = client
        .post(format!("{reopened}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("thread-id", thread)
        .json(&child)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let stream = response.text().await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "Desktop fork retry failed: {stream}"
    );
    assert!(stream.contains("response.completed"), "{stream}");
    let history = requests.lock().unwrap().last().unwrap()["messages"].to_string();
    for text in [
        "distinctive opening request",
        "first Desktop fork question",
        "second Desktop fork question",
    ] {
        assert!(history.contains(text), "{history}");
    }
    assert!(!history.contains("next question"), "{history}");

    let connection = rusqlite::Connection::open(&database_path).unwrap();
    let leaked_parent_suffix: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM messages
             WHERE session_key = ?1 AND item_json LIKE '%next question%')",
            [format!(
                "gateway\u{1f}{}",
                uuid::Uuid::new_v5(
                    &uuid::Uuid::NAMESPACE_URL,
                    b"thread-id\0checkpoint-desktop-fork"
                )
            )],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!leaked_parent_suffix);
}

#[tokio::test]
async fn context_checkpoint_reconciles_history_after_a_rewrite() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config.clone(), &database_path).await;
    let session = "checkpoint-after-history-rewrite";
    let token = request_context_checkpoint(&gateway_url, session).await;
    let client = reqwest::Client::new();

    // An earlier replay shortens the archive. The checkpoint still points
    // past its end, and can only supply the messages sent after it.
    let mut replay = responses_request();
    replay.as_object_mut().unwrap().remove("instructions");
    replay["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"distinctive opening request"}]},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"earlier retry"}]}
    ]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", session)
        .json(&replay)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.bytes().await.unwrap();

    let mut gateway = gateway_url;
    for reopen in [false, true] {
        if reopen {
            gateway = spawn_gateway_with_context(config.clone(), &database_path).await;
        }
        let response = replay_context_checkpoint(&gateway, session, &token).await;
        let status = response.status();
        let stream = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{stream}");
        assert!(stream.contains("response.completed"), "{stream}");
    }
    let history = requests.lock().unwrap().last().unwrap()["messages"].to_string();
    for text in [
        "distinctive opening request",
        "earlier retry",
        "next question",
    ] {
        assert!(history.contains(text), "{history}");
    }
    assert_eq!(history.matches("next question").count(), 1, "{history}");

    // Checkpoint the reconciled prefix so the next requests use an anchor
    // that still matches the archive, even when it grows an extra tail.
    let compacted: Value = client
        .post(format!("{gateway}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .header("x-session-id", session)
        .json(&json!({
            "model":"DeepSeek-V4-Flash-custom",
            "input":[
                {"type":"compaction","encrypted_content":token},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"next question"}]}
            ]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let aligned_token = compacted["output"][0]["encrypted_content"]
        .as_str()
        .unwrap();
    let mut follow_up = responses_request();
    follow_up["input"] = json!([
        {"type":"compaction","encrypted_content":aligned_token},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"shared follow-up"}]},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"old branch tail"}]}
    ]);
    for trim in [false, true] {
        if trim {
            follow_up["input"].as_array_mut().unwrap().pop();
        }
        let response = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("x-session-id", session)
            .json(&follow_up)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let stream = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{stream}");
        assert!(stream.contains("response.completed"), "{stream}");
        let history = requests.lock().unwrap().last().unwrap()["messages"].to_string();
        assert_eq!(history.matches("next question").count(), 1, "{history}");
        assert!(history.contains("shared follow-up"), "{history}");
        assert_eq!(history.contains("old branch tail"), !trim, "{history}");
    }
    let connection = rusqlite::Connection::open(database_path).unwrap();
    let length: usize = connection
        .query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))
        .unwrap();
    assert_eq!(length, 4, "the unmatched tail must leave active history");
}

#[tokio::test]
async fn context_rejects_a_checkpoint_from_another_session() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextStatusThenText).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;

    let token = request_context_checkpoint(&gateway_url, "thread-context-owner").await;
    let response = replay_context_checkpoint(&gateway_url, "thread-context-other", &token).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.text().await.unwrap();
    assert!(body.contains("belongs to context session"), "{body}");
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn context_expands_a_checkpoint_after_the_feature_is_disabled() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url.clone());
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;
    let session = "thread-context-disabled";
    let token = request_context_checkpoint(&gateway_url, session).await;

    // An archived session stays readable after the feature is switched off.
    let mut config = test_config(upstream_url);
    config.context.enabled = false;
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;
    let response = replay_context_checkpoint(&gateway_url, session, &token).await;
    assert_eq!(response.status(), StatusCode::OK);
    let stream = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();
    assert!(stream.contains("hello codex"), "missing answer: {stream}");

    let recorded = requests.lock().unwrap().clone();
    assert_eq!(
        recorded.len(),
        1,
        "the read-only path makes one round: {recorded:?}"
    );
    let replay = recorded[0].to_string();
    assert!(
        replay.contains("distinctive opening request"),
        "archived history was lost: {replay}"
    );
    assert!(replay.contains("next question"), "{replay}");
    assert!(
        !replay.contains("context_management"),
        "guidance leaked while the feature is off: {replay}"
    );
    assert!(
        !replay.contains("mixin_context_status"),
        "internal tools leaked while the feature is off: {replay}"
    );
}

#[tokio::test]
async fn context_official_route_keeps_the_upstream_status() {
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let (gateway_url, requests, _, _codex_home) = spawn_gateway_with_mock_official_context(
        OfficialWebSocketBehavior::RateLimitedHttp,
        Duration::from_secs(30),
        &database_path,
    )
    .await;
    let mut request = responses_request();
    request["model"] = json!("gpt-5.5-codex");

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
    assert!(body.contains("slow down"), "upstream body lost: {body}");
    assert_eq!(requests.lock().unwrap().len(), 1);
}

// Regression coverage for context pressure, persistence and transport boundaries.
#[tokio::test]
async fn context_growth_uses_a_baseline() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    config.context.growth_threshold_tokens = 500;
    config.context.protected_messages = 1;
    config.context.protected_tokens = 1;
    let db = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &db.path().join("context.db")).await;
    reqwest::Client::new().post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key").header("x-session-id", "review-growth")
        .json(&json!({"model":"DeepSeek-V4-Flash-custom", "stream":true,
            "input":[
                {"type":"message","role":"user","content":[{"type":"input_text","text":"opening"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"word ".repeat(500)}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"word ".repeat(500)}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}
            ]})).send().await.unwrap().bytes().await.unwrap();
    let request = requests.lock().unwrap()[0].to_string();
    assert!(
        request.contains("keep working"),
        "fresh low-pressure history needs a growth baseline: {request}"
    );
    assert!(
        !request.contains("oldest unprotected range"),
        "fresh low-pressure history must not demand compression: {request}"
    );
}

#[tokio::test]
async fn context_model_window() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    config.providers[0].cached_models[0].context_window = Some(16_000);
    let db = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &db.path().join("context.db")).await;
    reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "review-window")
        .json(&responses_request())
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let request = requests.lock().unwrap()[0].to_string();
    assert!(
        request.contains("of 16000"),
        "model window ignored: {request}"
    );
}

#[tokio::test]
async fn context_official_ws() {
    let db = tempfile::tempdir().unwrap();
    let (gateway, requests, _, _auth) = spawn_gateway_with_mock_official_context(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(5),
        &db.path().join("context.db"),
    )
    .await;
    let ws = gateway.replacen("http://", "ws://", 1);
    let mut request = format!("{ws}/v1/responses").into_client_request().unwrap();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    request
        .headers_mut()
        .insert("x-session-id", "review-ws".parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    let mut body = responses_request();
    body["model"] = json!("gpt-5.5-codex");
    body["type"] = json!("response.create");
    socket
        .send(WsMessage::Text(body.to_string().into()))
        .await
        .unwrap();
    let frames = tokio::time::timeout(
        Duration::from_secs(5),
        websocket_response_frames(&mut socket),
    )
    .await
    .unwrap();
    let completed: Value = frames
        .iter()
        .map(|frame| serde_json::from_str::<Value>(frame).unwrap())
        .find(|event| event["type"] == "response.completed")
        .unwrap();
    body["previous_response_id"] = completed["response"]["id"].clone();
    body["input"] = json!([{"type":"message","role":"user","content":[{"type":"input_text","text":"distinct WS continuation"}]}]);
    socket
        .send(WsMessage::Text(body.to_string().into()))
        .await
        .unwrap();
    let second_frames = tokio::time::timeout(
        Duration::from_secs(5),
        websocket_response_frames(&mut socket),
    )
    .await
    .unwrap();
    assert_eq!(
        requests.lock().unwrap().len(),
        2,
        "second WS response: {second_frames:?}"
    );
    let request = requests.lock().unwrap()[0].to_string();
    let continuation = requests.lock().unwrap()[1].to_string();
    assert!(
        continuation.contains("say hi"),
        "WS history lost: {continuation}"
    );
    assert_eq!(continuation.matches("distinct WS continuation").count(), 1);
    assert!(
        request.contains("mixin_context_compress"),
        "enabled engine bypassed by official WS: {request}"
    );
}

#[tokio::test]
async fn context_reader_keeps_lease() {
    use codex_mixin::config::ContextSettings;
    use codex_mixin::context::ContextEngine;
    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("context.db");
    let settings = ContextSettings {
        enabled: true,
        ..Default::default()
    };
    let engine = Arc::new(ContextEngine::open(settings.clone(), &path).unwrap());
    let _lease = engine.acquire_lease("review-lease").await.unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(300),
            engine.acquire_lease("review-lease")
        )
        .await
        .is_err(),
        "a held session must not hand out a second lease"
    );
    let reader = ContextEngine::open(settings, &path).unwrap();
    reader.stats(1_000_000, true).unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(300),
            engine.acquire_lease("review-lease")
        )
        .await
        .is_err(),
        "opening the stats reader deleted a live turn lease"
    );
}

#[tokio::test]
async fn context_second_checkpoint() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    let db = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &db.path().join("context.db")).await;
    let session = "review-checkpoint";
    let token = request_context_checkpoint(&gateway, session).await;
    let response = reqwest::Client::new().post(format!("{gateway}/v1/responses/compact"))
        .bearer_auth("gateway-key").header("x-session-id", session)
        .json(&json!({"model":"DeepSeek-V4-Flash-custom", "input":[
            {"type":"compaction","encrypted_content":token},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"after first checkpoint"}]}
        ]})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let second: Value = response.json().await.unwrap();
    let response = replay_context_checkpoint(
        &gateway,
        session,
        second["output"][0]["encrypted_content"].as_str().unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    response.bytes().await.unwrap();
    let recorded = requests.lock().unwrap()[0].to_string();
    assert!(
        recorded.contains("distinctive opening request"),
        "second compact lost original history: {recorded}"
    );
}

#[tokio::test]
async fn context_stream_before_done() {
    for enabled in [false, true] {
        let gate = Arc::new(tokio::sync::Notify::new());
        let sender_gate = gate.clone();
        let app = Router::new().route("/v1/responses", post(move || {
            let gate = sender_gate.clone();
            async move {
                let stream = async_stream::stream! {
                    yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"review-stream\"}}\n\n"));
                    yield Ok(bytes::Bytes::from_static(b"event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_progress\"}}\n\nevent: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"item_id\":\"rs_progress\",\"delta\":\"Working on the request\"}\n\nevent: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_progress\",\"call_id\":\"call_progress\",\"name\":\"shell\",\"arguments\":\"\"}}\n\nevent: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"item_id\":\"fc_progress\",\"delta\":\"{}\"}\n\n"));
                    gate.notified().await;
                    yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"review-stream\",\"status\":\"completed\",\"output\":[]}}\n\n"));
                };
                Response::builder().header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(stream)).unwrap()
            }
        }));
        let upstream = spawn_router(app).await;
        let mut config = test_config(upstream);
        config.context.enabled = enabled;
        config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
        config.providers[0].api_path = "/v1/responses".to_owned();
        let db = tempfile::tempdir().unwrap();
        let gateway = spawn_gateway_with_context(config, &db.path().join("context.db")).await;
        let first_chunk = tokio::time::timeout(Duration::from_secs(10), async {
            let response = reqwest::Client::new()
                .post(format!("{gateway}/v1/responses"))
                .bearer_auth("gateway-key")
                .header("x-session-id", "review-stream")
                .json(&responses_request())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let mut stream = response.bytes_stream();
            let mut progress = Vec::new();
            while !String::from_utf8_lossy(&progress)
                .contains("response.function_call_arguments.delta")
            {
                progress.extend_from_slice(&stream.next().await.unwrap().unwrap());
            }
            assert!(String::from_utf8_lossy(&progress).contains("Working on the request"));
            assert!(!String::from_utf8_lossy(&progress).contains("response.completed"));
            progress
        })
        .await;
        assert!(
            first_chunk.is_ok(),
            "context enabled={enabled}: no SSE delivered before upstream completes"
        );
        if enabled {
            let engine = Arc::new(
                codex_mixin::context::ContextEngine::open(
                    codex_mixin::config::ContextSettings {
                        enabled: true,
                        ..Default::default()
                    },
                    &db.path().join("context.db"),
                )
                .unwrap(),
            );
            let sessions = engine.sessions().unwrap();
            assert_eq!(sessions.len(), 1);
            let session = &sessions[0].session;
            let released = tokio::time::timeout(Duration::from_secs(5), async {
                let lease = engine.acquire_lease(session).await.unwrap();
                drop(lease);
            })
            .await;
            gate.notify_one();
            assert!(
                released.is_ok(),
                "client disconnect must release the context turn before upstream completes"
            );
        } else {
            gate.notify_one();
        }
    }
}

#[tokio::test]
async fn context_websocket_close_releases_lease_before_upstream_finishes() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let sender_gate = gate.clone();
    let app = Router::new().route("/v1/responses", post(move || {
        let gate = sender_gate.clone();
        async move {
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"review-ws-cancel\"}}\n\n"));
                gate.acquire().await.unwrap().forget();
                yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"review-ws-cancel\",\"status\":\"completed\",\"output\":[]}}\n\n"));
            };
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap()
        }
    }));
    let upstream = spawn_router(app).await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    let database = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let websocket_url = gateway.replacen("http://", "ws://", 1);

    let connect = || {
        let mut request = format!("{websocket_url}/v1/responses")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
        request
            .headers_mut()
            .insert("x-session-id", "thread-ws-stop-resume".parse().unwrap());
        request
    };

    let (mut stopped, _) = connect_async(connect()).await.unwrap();
    let mut body = responses_request();
    body["type"] = json!("response.create");
    stopped
        .send(WsMessage::Text(body.to_string().into()))
        .await
        .unwrap();
    let progress = tokio::time::timeout(Duration::from_secs(5), stopped.next())
        .await
        .expect("first WS turn did not emit progress")
        .unwrap()
        .unwrap();
    assert!(matches!(progress, WsMessage::Text(_)));
    drop(stopped);

    let (mut resumed, _) = connect_async(connect()).await.unwrap();
    resumed
        .send(WsMessage::Text(body.to_string().into()))
        .await
        .unwrap();
    let progress = tokio::time::timeout(Duration::from_secs(2), resumed.next()).await;
    let resumed_before_upstream_finishes = matches!(
        progress,
        Ok(Some(Ok(WsMessage::Text(text)))) if text.contains("response.created")
    );

    // Release both upstream rounds after measuring cancellation. This also lets
    // the red case unwind cleanly when the first WS handler missed its Close.
    gate.add_permits(8);
    let completion = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(message) = resumed.next().await {
            let message = message.unwrap();
            if let WsMessage::Text(text) = message
                && text.contains("response.completed")
            {
                break;
            }
        }
    })
    .await;
    assert!(
        completion.is_ok(),
        "resumed WS turn did not complete after releasing upstream"
    );
    assert!(
        resumed_before_upstream_finishes,
        "closing the first WS must release its session lease before the upstream completes"
    );
}

#[tokio::test]
async fn context_recompact_validates() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("context.db");
    let gateway = spawn_gateway_with_context(config, &path).await;
    let token = request_context_checkpoint(&gateway, "checkpoint-owner").await;
    for (session, token) in [
        ("another-session", token),
        (
            "checkpoint-owner",
            "codex-mixin:context:v2:corrupted".to_owned(),
        ),
    ] {
        let response = reqwest::Client::new().post(format!("{gateway}/v1/responses/compact"))
            .bearer_auth("gateway-key").header("x-session-id", session)
            .json(&json!({"model":"DeepSeek-V4-Flash-custom", "input":[
                {"type":"compaction","encrypted_content":token},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"must not replace history"}]}
            ]})).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert!(requests.lock().unwrap().is_empty());
    let connection = rusqlite::Connection::open(&path).unwrap();
    let history: String = connection
        .query_row("SELECT group_concat(item_json) FROM messages", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(!history.contains("must not replace history"));
}

/// Two turns of one session used to refuse the second one with "context
/// session is busy with another turn". The arriving turn waits for the live
/// holder now, so both finish.
#[tokio::test]
async fn concurrent_turns_of_one_session_wait_instead_of_failing() {
    let (upstream_url, _requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;

    let send = |index: usize| {
        let gateway_url = gateway_url.clone();
        async move {
            let mut body = responses_request();
            body["input"][1]["content"][0]["text"] = json!(format!("say hi {index}"));
            reqwest::Client::new()
                .post(format!("{gateway_url}/v1/responses"))
                .bearer_auth("gateway-key")
                .header("x-session-id", "thread-concurrent-turns")
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    let (first, second) = tokio::join!(send(0), send(1));
    assert_eq!(first.status(), StatusCode::OK, "first turn");
    assert_eq!(
        second.status(),
        StatusCode::OK,
        "the second turn waits for the lease instead of failing"
    );
    for response in [first, second] {
        let stream = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();
        assert!(stream.contains("hello codex"), "missing answer: {stream}");
    }
}

/// An auxiliary request with other instructions replays a longer history that
/// diverges inside the main session's summary. It must fork so the main replay
/// keeps its compressed view (issue #138).
#[tokio::test]
async fn divergent_auxiliary_replay_preserves_main_summary() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextCompressThenText).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    config.context.protected_messages = 1;
    config.context.protected_tokens = 1;
    configure_baidu_policy(&mut config);
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config.clone(), &database_path).await;
    let client = reqwest::Client::new();
    let mut main = responses_request();
    main["input"] = json!([
        {"type":"message","role":"developer","content":[{"type":"input_text","text":"dev rules"}]},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"explore two ideas"}]},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":format!("alpha {}", "word ".repeat(400))}]},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":format!("beta {}", "word ".repeat(400))}]},
        {"type":"configuration_update","reasoning":{"effort":"high"}},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}
    ]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-persona-summary")
        .json(&main)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.unwrap();

    let mut auxiliary = main.clone();
    auxiliary["instructions"] = json!("Review this conversation.");
    auxiliary["input"][2]["content"][0]["text"] = json!("different analysis");
    auxiliary["input"].as_array_mut().unwrap().extend([
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"review"}]}),
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"more review"}]}),
    ]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-persona-summary")
        .json(&auxiliary)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.unwrap();

    let connection = rusqlite::Connection::open(&database_path).unwrap();
    let fork_count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE session_key LIKE '%sub:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fork_count, 1, "auxiliary request must fork");

    let gateway_url = spawn_gateway_with_context(config, &database_path).await;
    auxiliary["instructions"] = json!("Review after restart.");
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-persona-summary")
        .json(&auxiliary)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.unwrap();
    let fork_count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE session_key LIKE '%sub:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fork_count, 2, "auxiliary request must fork after restart");

    let before_replay = requests.lock().unwrap().len();
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-persona-summary")
        .json(&main)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.unwrap();
    let view = requests.lock().unwrap()[before_replay]["messages"].to_string();
    assert!(
        view.contains("<context_summary"),
        "main summary missing: {view}"
    );
    let blocks: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM segments s JOIN sessions t
             ON s.session_key = t.session_key AND s.revision = t.revision
             WHERE t.session_key NOT LIKE '%sub:%' AND s.kind = 'block'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(blocks > 0, "main session lost its block");
}

/// A session-title style request carries its own instructions text and a fresh
/// message line. It must land on its own session so it cannot take the main
/// turn's lease or rewrite the archived view.
#[tokio::test]
async fn auxiliary_persona_forks_off_the_main_session() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config.clone(), &database_path).await;
    let client = reqwest::Client::new();
    let completed_id = |mut bytes: Vec<u8>| {
        let event = drain_events(&mut bytes)
            .into_iter()
            .find(|event| event.event.as_deref() == Some("response.completed"))
            .unwrap();
        let data: Value = serde_json::from_str(&event.data).unwrap();
        data["response"]["id"].as_str().unwrap().to_owned()
    };

    let main = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-persona")
        .json(&responses_request())
        .send()
        .await
        .unwrap();
    assert_eq!(main.status(), StatusCode::OK);
    let main_id = completed_id(main.bytes().await.unwrap().to_vec());

    let title_body = json!({
        "model": "DeepSeek-V4-Flash-custom",
        "stream": true,
        "instructions": "Create a concise title for a session.",
        "input": [
            {"type":"message","role":"user","content":[{"type":"input_text","text":"Name the session"}]}
        ]
    });
    let title = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "thread-persona")
        .json(&title_body)
        .send()
        .await
        .unwrap();
    assert_eq!(title.status(), StatusCode::OK);
    let title_id = completed_id(title.bytes().await.unwrap().to_vec());

    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "round count: {recorded:?}");
    let title_view = recorded[1]["messages"].to_string();
    assert!(title_view.contains("Name the session"), "{title_view}");
    assert!(
        !title_view.contains("dev rules"),
        "the auxiliary request inherited the main view: {title_view}"
    );

    // A restarted gateway has no in-memory instruction anchors. Each delta
    // still names a completed turn in its own archive, even with new instructions.
    let reopened = spawn_gateway_with_context(config, &database_path).await;
    let resume = |session: &str, previous: &str, instructions: &str, input: Value| {
        client
            .post(format!("{reopened}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("x-session-id", session)
            .json(&json!({
                "model":"DeepSeek-V4-Flash-custom", "stream":true,
                "previous_response_id":previous, "instructions":instructions,
                "input":input
            }))
            .send()
    };
    let delta = json!([{"type":"message","role":"user","content":"continue here"}]);
    let foreign = resume(
        "other-thread",
        &main_id,
        "New main instructions",
        delta.clone(),
    )
    .await
    .unwrap();
    assert_eq!(foreign.status(), StatusCode::BAD_REQUEST);
    assert!(
        foreign
            .text()
            .await
            .unwrap()
            .contains("belongs to context session")
    );
    let title_instructions = title_body["instructions"].as_str().unwrap();
    for (id, instructions, expected, excluded, input) in [
        (
            &main_id,
            "New main instructions",
            "say hi",
            "Name the session",
            delta.clone(),
        ),
        (
            &title_id,
            title_instructions,
            "Name the session",
            "say hi",
            delta,
        ),
        (
            &title_id,
            title_instructions,
            "Name the session",
            "say hi",
            json!("continue here"),
        ),
    ] {
        let response = resume("thread-persona", id, instructions, input)
            .await
            .unwrap();
        let status = response.status();
        let stream = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{stream}");
        let recorded = requests.lock().unwrap();
        let last = recorded.last().unwrap();
        assert!(last["system"].to_string().contains(instructions));
        let history = last["messages"].to_string();
        for text in [expected, "hello codex", "continue here"] {
            assert_eq!(history.matches(text).count(), 1, "{history}");
        }
        assert!(!history.contains(excluded), "{history}");
    }
    assert_eq!(requests.lock().unwrap().len(), 5);

    let connection = rusqlite::Connection::open(&database_path).unwrap();
    let keys: String = connection
        .query_row(
            "SELECT group_concat(session_key, ' ') FROM sessions",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        keys.contains("sub:"),
        "the auxiliary request needs its own session: {keys}"
    );
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2, "main and forked sessions: {keys}");
}

#[tokio::test]
async fn repeated_provider_response_id_cannot_choose_between_personas() {
    // This native Responses fixture always returns the same response ID.
    let (upstream, requests) = spawn_baidu_protocol_upstream().await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    configure_custom_headers_from_env(&mut config);
    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("context.db");
    let gateway = spawn_gateway_with_context(config, &path).await;
    let client = reqwest::Client::new();
    let send = |body: Value| {
        client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("x-session-id", "same-thread")
            .json(&body)
            .send()
    };
    for (instructions, text) in [("Main", "Solve this"), ("Helper", "Create a title")] {
        let response = send(json!({
            "model":"gpt-5.6-sol-custom", "stream":true, "instructions":instructions,
            "input":[{"type":"message","role":"user","content":text}]
        }))
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let stream = response.text().await.unwrap();
        assert!(stream.contains("resp_baidu"), "{stream}");
    }
    let connection = rusqlite::Connection::open(&path).unwrap();
    let owners: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM responses WHERE response_id = 'resp_baidu'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owners, 2);

    for instructions in ["Main", "Helper", ""] {
        let response = send(json!({
            "model":"gpt-5.6-sol-custom", "stream":true, "instructions":instructions,
            "previous_response_id":"resp_baidu", "input":"continue"
        }))
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let message = response.text().await.unwrap();
        assert!(message.contains("ambiguous response id"), "{message}");
    }
    assert_eq!(requests.lock().unwrap().len(), 2);
    let history: i64 = connection
        .query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))
        .unwrap();
    assert_eq!(history, 2);
}

#[tokio::test]
async fn codex_stamp_replay_unchanged_control() {
    check_stamp_replay("unchanged", true, true).await;
}

#[tokio::test]
async fn codex_stamp_replay_edited_text_control() {
    check_stamp_replay("edit", false, false).await;
    // Moving a standalone turn ID is an edit regardless of body retention.
    check_stamp_replay("move", true, false).await;
    check_stamp_replay("move_expired", true, false).await;
}

#[tokio::test]
async fn codex_stamp_replay_missing_metadata_after_reopen() {
    check_stamp_replay("metadata", true, false).await;
}

#[tokio::test]
async fn codex_stamp_replay_empty_reasoning_after_reopen() {
    check_stamp_replay("content", true, false).await;
}

#[tokio::test]
async fn codex_stamp_replay_both_without_restart() {
    check_stamp_replay("both", false, false).await;
}

#[tokio::test]
async fn codex_stamp_replay_both_with_instructions_after_reopen() {
    check_stamp_replay("both", true, true).await;
}

// A fresh router reads the original database with no in-memory persona cache.
// A warm router exercises the same comparison without replacing the gateway.
async fn check_stamp_replay(change: &str, reopen: bool, instructions: bool) {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextCompressThenText).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    config.context.protected_messages = 1;
    config.context.protected_tokens = 1;
    configure_baidu_policy(&mut config);
    let database = tempfile::tempdir().unwrap();
    let path = database.path().join("context.db");
    let mut gateway = spawn_gateway_with_context(config.clone(), &path).await;
    let client = reqwest::Client::new();
    let turn = "00000000-0000-4000-8000-000000000001";
    let mut body = responses_request();
    if !instructions {
        body.as_object_mut().unwrap().remove("instructions");
    }
    body["input"].as_array_mut().unwrap().extend([
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"alpha ".repeat(400)}],
            "metadata":{"turn_id":turn},"internal_chat_message_metadata_passthrough":{"turn_id":turn,"create_time":42}}),
        json!({"type":"reasoning","content":[],"summary":[],
            "metadata":{"turn_id":turn},"internal_chat_message_metadata_passthrough":{"turn_id":turn}}),
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}),
    ]);
    let moved = ["move", "move_expired"].contains(&change);
    if moved {
        body["input"][2]
            .as_object_mut()
            .unwrap()
            .remove("internal_chat_message_metadata_passthrough");
    }
    for pass in 0..2 {
        if pass == 1 && reopen {
            gateway = spawn_gateway_with_context(config.clone(), &path).await;
        }
        let offset = requests.lock().unwrap().len();
        let response = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("x-session-id", "stamp-replay")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.bytes().await.unwrap();
        // Inspect the first upstream request on replay, before any re-compression.
        let view =
            requests.lock().unwrap()[offset + usize::from(pass == 0)]["messages"].to_string();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let counts: (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM sessions),(SELECT count(*) FROM messages),
             (SELECT count(*) FROM blocks),(SELECT count(*) FROM segments WHERE kind='block')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        let summary = view.contains("<context_summary");
        if pass == 1 && (moved || change == "edit") {
            let raw = if moved {
                "alpha alpha"
            } else {
                "corrected text"
            };
            assert!(!summary && view.contains(raw), "{change}");
            assert_eq!(counts.3, 0, "{change}");
            return;
        }
        assert!(
            summary && !view.contains("alpha alpha"),
            "pass={pass} change={change} reopen={reopen} instructions={instructions} summary={summary} raw={} (sessions, messages, blocks, active_blocks)={counts:?}",
            view.contains("alpha alpha")
        );
        assert_eq!(counts, (1, 5, 1, 1));
        if pass == 1 {
            return;
        }
        if moved {
            body["input"][2].as_object_mut().unwrap().remove("metadata");
            body["input"][2]["internal_chat_message_metadata_passthrough"] =
                json!({"turn_id":turn});
            if change == "move_expired" {
                conn.execute(
                    "UPDATE messages SET item_json = '', expired_at = unixepoch()
                     WHERE reference IN ('m000003', 'm000004')",
                    [],
                )
                .unwrap();
            }
        }
        if change == "both" && reopen {
            // Digests captured from the same fixture on v3 before this fix.
            // Expire the summarized pair so reopening cannot rehash their bodies.
            conn.execute_batch(
                "ALTER TABLE messages DROP COLUMN legacy_fingerprint;
                 PRAGMA user_version = 3;
                 UPDATE messages SET item_json = '', expired_at = unixepoch(),
                    fingerprint = CASE reference
                        WHEN 'm000003' THEN '9e900d44c3c27838a719374268a4e5c1bbd8fadcf956c0395b3296585af4c4d0'
                        WHEN 'm000004' THEN 'dd0e26ba36ed7f65351b73a25167d7ad33f90f4c5bef429620222c886bced4fd'
                    END WHERE reference IN ('m000003', 'm000004');",
            )
            .unwrap();
        }
        if ["metadata", "both"].contains(&change) {
            for i in [2, 3] {
                body["input"][i].as_object_mut().unwrap().remove("metadata");
            }
        }
        if ["content", "both"].contains(&change) {
            body["input"][3].as_object_mut().unwrap().remove("content");
        }
        if change == "edit" {
            body["input"][2]["content"][0]["text"] = json!("corrected text");
        }
    }
}

// Recorded field layout of Codex 0.180.0-alpha.5.1: a normal model sends
// top-level tools; a Lite model prepends additional_tools to the same history.
fn lite_inventory(label: &str) -> Value {
    json!({"type":"additional_tools", "role":"developer", "id":format!("at_{label}"),
        "tools":[{"type":"namespace","name":"functions","tools":[
            {"type":"custom","name":label,"description":"Fixture","format":{"type":"text"}},
            {"type":"function","name":"wait","parameters":{"type":"object","properties":{}}}
        ]}, {"type":"tool_search","execution":"client","description":"Find fixture tools","parameters":{"type":"object","properties":{"query":{"type":"string"}}}}]})
}

fn wire_inventories(request: &Value) -> Vec<&Value> {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "additional_tools")
        .collect()
}

struct LiteGateway {
    gateway: String,
    requests: Arc<Mutex<Vec<Value>>>,
    headers: Arc<Mutex<Vec<HeaderMap>>>,
    baidu_requests: Arc<Mutex<Vec<Value>>>,
    _auth: tempfile::TempDir,
}

async fn lite_gateway() -> LiteGateway {
    let (baidu, baidu_requests) = spawn_baidu_protocol_upstream().await;
    let (official, requests, _, _, _, headers) =
        spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let auth = tempfile::tempdir().unwrap();
    let path = auth.path().join("auth.json");
    std::fs::write(
        &path,
        r#"{"tokens":{"access_token":"codex-oauth-token","account_id":"account-1"}}"#,
    )
    .unwrap();
    let mut cfg = test_config(baidu);
    configure_baidu_policy(&mut cfg);
    configure_custom_headers_from_env(&mut cfg);
    let provider = &mut cfg.providers[0];
    provider.id = "baidu-oneapi".to_owned();
    provider.model_source = ProviderModelSource::BaiduOneApi;
    let model = ProviderModel {
        id: "gpt-6.3-astra".to_owned(),
        ..Default::default()
    };
    provider.selected_models.push(model.id.clone());
    provider.cached_models.push(model.clone());
    cfg.codex_auth_path = path.clone();
    configure_default_official_fixture(&mut cfg, path);
    cfg.default_openai_provider
        .as_mut()
        .unwrap()
        .cached_models
        .push(model);
    cfg.official_responses_url = format!("{official}/v1/responses");
    cfg.context.enabled = true;
    LiteGateway {
        gateway: spawn_gateway_with_config(cfg).await,
        requests,
        headers,
        baidu_requests,
        _auth: auth,
    }
}

async fn switch_checkpoint(gateway: &str, thread: &str, archived_inventory: bool) -> Value {
    let mut history = responses_request()["input"].as_array().unwrap().clone();
    if archived_inventory {
        history.insert(0, lite_inventory("obsolete"));
    }
    let res = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .header("x-session-id", thread)
        .json(&json!({"model":"gpt-6.3-astra-baidu-oneapi","input":history}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let checkpoint = res.json::<Value>().await.unwrap()["output"][0].clone();
    assert!(
        checkpoint["encrypted_content"]
            .as_str()
            .unwrap()
            .starts_with("codex-mixin:context:v2:")
    );
    checkpoint
}

fn official_follow_up(checkpoint: &Value, tools: Option<&Value>) -> Value {
    let mut input: Vec<_> = tools.into_iter().cloned().collect();
    input.push(checkpoint.clone());
    input.push(json!({"type":"message","role":"user","content":[{"type":"input_text","text":"fixture follow-up"}]}));
    json!({"model":"gpt-6.3-astra","stream":true,"tool_choice":"auto","input":input})
}

#[tokio::test]
async fn checkpoint_replay_preserves_current_responses_lite_inventory() {
    let LiteGateway {
        gateway,
        requests,
        baidu_requests,
        _auth,
        ..
    } = lite_gateway().await;
    let client = reqwest::Client::new();
    let thread = "checkpoint-tool-inventory";
    let mut initial = responses_request();
    initial["model"] = json!("gpt-6.3-astra-baidu-oneapi");
    let first = client
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", thread)
        .json(&initial)
        .send()
        .await
        .unwrap();
    assert!(first.text().await.unwrap().contains("response.completed"));
    let plain = baidu_requests.lock().unwrap()[0]["body"].clone();
    assert!(
        plain["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| initial["tools"].as_array().unwrap().contains(tool))
    );
    assert!(wire_inventories(&plain).is_empty());
    let checkpoint = switch_checkpoint(&gateway, thread, true).await;
    let active = lite_inventory("exec");
    let changed = lite_inventory("replacement");
    let empty = json!({"type":"additional_tools","role":"developer","tools":[]});
    for current in [Some(&active), Some(&changed), Some(&empty), None] {
        let mut body = official_follow_up(&checkpoint, current);
        if current.is_none() {
            body["tools"] = json!([]);
        }
        let res = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("x-session-id", thread)
            .header("x-openai-internal-codex-responses-lite", "true")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.text().await.unwrap().contains("response.completed"));
        let wire = requests.lock().unwrap();
        let last = wire.last().unwrap();
        assert_eq!(
            wire_inventories(last),
            current.into_iter().collect::<Vec<_>>()
        );
        if let Some(decl) = current {
            assert_eq!(&last["input"][0], decl);
        }
        assert!(!last.to_string().contains("obsolete"));
    }
    let mut updated = official_follow_up(&checkpoint, Some(&active));
    updated["input"].as_array_mut().unwrap().push(empty.clone());
    let late = client
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", thread)
        .header("x-openai-internal-codex-responses-lite", "true")
        .json(&updated)
        .send()
        .await
        .unwrap();
    assert!(late.text().await.unwrap().contains("response.completed"));
    assert_eq!(
        wire_inventories(requests.lock().unwrap().last().unwrap()),
        vec![&active, &empty]
    );
    let before = requests.lock().unwrap().len();
    let rejected = client
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "other-context-owner")
        .json(&official_follow_up(&checkpoint, Some(&active)))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert_eq!(requests.lock().unwrap().len(), before);
}

#[tokio::test]
async fn checkpoint_tools_on_websocket_follow_only_the_bound_response() {
    let LiteGateway {
        gateway,
        requests,
        headers: forwarded_headers,
        baidu_requests,
        _auth,
    } = lite_gateway().await;
    let thread = "ws-checkpoint-tools";
    let checkpoint = switch_checkpoint(&gateway, thread, false).await;
    let mut handshake = format!("{}/v1/responses", gateway.replacen("http://", "ws://", 1))
        .into_client_request()
        .unwrap();
    let headers = handshake.headers_mut();
    headers.insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    headers.insert("x-session-id", thread.parse().unwrap());
    let (mut socket, _) = connect_async(handshake).await.unwrap();
    let active = lite_inventory("exec");
    let changed = lite_inventory("replacement");
    let mut previous = Value::Null;
    for step in 0..7 {
        let mut body = match step {
            0 | 5 | 6 => official_follow_up(&checkpoint, Some(&active)),
            2 => official_follow_up(&checkpoint, Some(&changed)),
            _ => {
                json!({"model":"gpt-6.3-astra","previous_response_id":previous,"input":[{"type":"message","role":"user","content":"another fixture turn"}]})
            }
        };
        if step == 4 {
            body["tools"] = json!([]);
        }
        body["type"] = json!("response.create");
        if step != 5 {
            body["client_metadata"] = json!({"ws_request_header_x_openai_internal_codex_responses_lite":if step==6 {"false"} else {"true"}});
        }
        socket
            .send(WsMessage::Text(body.to_string().into()))
            .await
            .unwrap();
        let frames = websocket_response_frames(&mut socket).await;
        let completed = frames
            .iter()
            .filter_map(|f| serde_json::from_str::<Value>(f).ok())
            .find(|f| f["type"] == "response.completed")
            .unwrap_or_else(|| panic!("{frames:?}"));
        previous = completed["response"]["id"].clone();
        let expected = match step {
            0 | 1 => Some(&active),
            2 | 3 => Some(&changed),
            _ => None,
        };
        assert_eq!(
            forwarded_headers
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .get("x-openai-internal-codex-responses-lite")
                .and_then(|h| h.to_str().ok()),
            (step < 5).then_some("true")
        );
        let wire = requests.lock().unwrap();
        assert_eq!(
            wire_inventories(wire.last().unwrap()),
            expected.into_iter().collect::<Vec<_>>(),
            "step {step}"
        );
    }
    let before = requests.lock().unwrap().len();
    // Even a valid id on this socket cannot carry the official scope to Baidu.
    let other = json!({"type":"response.create","model":"gpt-6.3-astra-baidu-oneapi","previous_response_id":previous,"input":[]});
    socket
        .send(WsMessage::Text(other.to_string().into()))
        .await
        .unwrap();
    let error = websocket_response_frames(&mut socket).await.join("\n");
    assert!(
        error.contains("response.failed") && error.contains("belongs to model"),
        "{error}"
    );
    assert_eq!(requests.lock().unwrap().len(), before);
    assert!(baidu_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn checkpoint_ws_does_not_reactivate_a_narrowed_inventory() {
    let LiteGateway {
        gateway,
        requests,
        _auth,
        ..
    } = lite_gateway().await;
    let thread = "ws-narrowed-inventory";
    let checkpoint = switch_checkpoint(&gateway, thread, false).await;
    let mut handshake = format!("{}/v1/responses", gateway.replacen("http://", "ws://", 1))
        .into_client_request()
        .unwrap();
    let headers = handshake.headers_mut();
    headers.insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    headers.insert("x-session-id", thread.parse().unwrap());
    let (mut socket, _) = connect_async(handshake).await.unwrap();
    let metadata = json!({"ws_request_header_x_openai_internal_codex_responses_lite":"true"});
    let mut body = official_follow_up(&checkpoint, Some(&lite_inventory("exec")));
    body["type"] = json!("response.create");
    body["tool_choice"] = json!("auto");
    body["client_metadata"] = metadata.clone();
    socket
        .send(WsMessage::Text(body.to_string().into()))
        .await
        .unwrap();
    let frames = websocket_response_frames(&mut socket).await;
    let id = frames
        .iter()
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .find(|v| v["type"] == "response.completed")
        .unwrap()["response"]["id"]
        .clone();
    let mut delta = json!({"type":"response.create","model":"gpt-6.3-astra","previous_response_id":id,"input":[{"type":"message","role":"user","content":"pause tools"}],"client_metadata":metadata,"tool_choice":"none"});
    socket
        .send(WsMessage::Text(delta.to_string().into()))
        .await
        .unwrap();
    let paused = websocket_response_frames(&mut socket).await;
    let paused = paused
        .iter()
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .find(|r| r["type"] == "response.completed")
        .unwrap();
    assert!(wire_inventories(requests.lock().unwrap().last().unwrap()).is_empty());
    delta["previous_response_id"] = paused["response"]["id"].clone();
    delta["tool_choice"] = json!("auto");
    socket
        .send(WsMessage::Text(delta.to_string().into()))
        .await
        .unwrap();
    let error = websocket_response_frames(&mut socket).await.join("\n");
    assert!(
        error.contains("response.failed") && error.contains("resend the full request"),
        "{error}"
    );
    assert_eq!(requests.lock().unwrap().len(), 2);
}

/// Each call starts a new socket (or independent HTTP request); this reaches
/// the durable response-id reconstruction rather than same-socket inheritance.
async fn unbound_lite_turn(gateway: &str, thread: &str, websocket: bool, mut body: Value) -> Value {
    if websocket {
        let mut handshake = format!("{}/v1/responses", gateway.replacen("http://", "ws://", 1))
            .into_client_request()
            .unwrap();
        handshake
            .headers_mut()
            .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
        handshake
            .headers_mut()
            .insert("x-session-id", thread.parse().unwrap());
        let (mut socket, _) = connect_async(handshake).await.unwrap();
        body["type"] = json!("response.create");
        body["client_metadata"] =
            json!({"ws_request_header_x_openai_internal_codex_responses_lite":"true"});
        socket
            .send(WsMessage::Text(body.to_string().into()))
            .await
            .unwrap();
        let frames = websocket_response_frames(&mut socket).await;
        return serde_json::from_str(frames.last().unwrap()).unwrap();
    }
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", thread)
        .header("x-openai-internal-codex-responses-lite", "true")
        .json(&body)
        .send()
        .await
        .unwrap();
    if response.status() != StatusCode::OK {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        return json!({"error":response.text().await.unwrap()});
    }
    let mut bytes = response.bytes().await.unwrap().to_vec();
    drain_events(&mut bytes)
        .into_iter()
        .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
        .find(|event| event["type"] == "response.completed" || event["type"] == "response.failed")
        .expect("no terminal event")
}

#[tokio::test]
async fn checkpoint_unbound_lite_chains_use_only_the_current_scope() {
    for websocket in [false, true] {
        let LiteGateway {
            gateway,
            requests,
            _auth,
            ..
        } = lite_gateway().await;
        let thread = "unbound-lite-chain";
        let cp = switch_checkpoint(&gateway, thread, true).await;
        let open = official_follow_up(&cp, Some(&lite_inventory("current")));
        let first = unbound_lite_turn(&gateway, thread, websocket, open).await;
        assert_eq!(first["type"], "response.completed");
        let mut next = json!({"model":"gpt-6.3-astra","stream":true,"previous_response_id":first["response"]["id"],"input":[{"type":"message","role":"user","content":"never-append-rejected-input"}]});
        let foreign = unbound_lite_turn(&gateway, "other-owner", websocket, next.clone()).await;
        assert!(
            foreign.to_string().contains("belongs to context session"),
            "{foreign}"
        );
        let unknown_body = {
            let mut b = next.clone();
            b["previous_response_id"] = json!("resp_unknown");
            b
        };
        let unknown = unbound_lite_turn(&gateway, thread, websocket, unknown_body).await;
        assert!(
            unknown.to_string().contains("unknown response id"),
            "{unknown}"
        );
        let omitted = unbound_lite_turn(&gateway, thread, websocket, next.clone()).await;
        assert!(
            omitted.to_string().contains("resend the full request"),
            "{omitted}"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
        next["input"][0]["content"] = json!("accepted-input");
        let replacement = lite_inventory("new-only");
        for case in 0..4 {
            let mut body = next.clone();
            let expected = match case {
                0 => {
                    body["tools"] = json!([]);
                    None
                }
                1 => {
                    body["input"]
                        .as_array_mut()
                        .unwrap()
                        .insert(0, replacement.clone());
                    Some(&replacement)
                }
                2 => {
                    body["tool_choice"] = json!("none");
                    None
                }
                _ => {
                    body = official_follow_up(&cp, Some(&replacement));
                    Some(&replacement)
                }
            };
            let done = unbound_lite_turn(&gateway, thread, websocket, body).await;
            assert_eq!(done["type"], "response.completed", "{done}");
            next["previous_response_id"] = done["response"]["id"].clone();
            let posts = requests.lock().unwrap();
            let last = posts.last().unwrap();
            assert_eq!(
                wire_inventories(last),
                expected.into_iter().collect::<Vec<_>>()
            );
            assert!(!last.to_string().contains("obsolete"));
            assert!(!last.to_string().contains("never-append-rejected-input"));
        }
    }
}
