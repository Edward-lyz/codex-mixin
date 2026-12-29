use super::*;
use crate::context::request_context_checkpoint;

#[tokio::test]
async fn maps_fast_service_tier_to_anthropic_request_and_beta() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.providers[0].anthropic_beta = Some("existing-beta".to_owned());
    let gateway_url = spawn_gateway_with_config(config).await;
    let mut request = responses_request();
    request["service_tier"] = json!("priority");

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();

    let upstream_request = requests.lock().unwrap()[0].clone();
    assert_eq!(upstream_request["speed"], "fast");
    assert_eq!(
        upstream_request["__anthropic_beta"],
        "existing-beta,fast-mode-2026-02-01"
    );
}

#[tokio::test]
async fn responses_normalizes_images_with_or_without_the_message_type() {
    let (upstream, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let image = png_data_url(2000, 1000);
    let mut request = json!({
        "model":"gpt-5.6-sol-custom","stream":true,
        "input":[{"role":"user","content":[
            {"type":"input_text","text":"Read the heading."},
            {"type":"input_image","image_url":image,"detail":"high"}
        ]}]
    });
    // Exercise the short form first, then replay it with a warm cache.
    // Both envelopes must send the same normalized bytes.
    for explicit in [false, true, false] {
        if explicit {
            request["input"][0]["type"] = json!("message");
        } else {
            request["input"][0].as_object_mut().unwrap().remove("type");
        }
        let response = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .text()
                .await
                .unwrap()
                .contains("response.completed")
        );
    }
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 3);
    let expected = &sent[1]["messages"][0]["content"];
    assert_eq!(expected[0]["text"], "Read the heading.");
    let url = expected[1]["image_url"]["url"].as_str().unwrap();
    assert_eq!(data_url_dimensions(url), (1568, 784));
    for body in sent.iter() {
        assert_eq!(body["messages"][0]["role"], "user");
        assert!(body["messages"][0].get("content") == Some(expected));
    }
}

#[tokio::test]
async fn responses_parallel_tool_results_keep_media_after_all_results() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let config = test_config(upstream_url);
    let gateway_url = spawn_gateway_with_config(config).await;
    let image = png_data_url(16, 16);
    let mut request = responses_request();
    request["tools"] = json!([
        {"type":"function","name":"view_image","description":"view an image","parameters":{"type":"object","properties":{"path":{"type":"string"}}}},
        {"type":"function","name":"exec_command","description":"run shell","parameters":{"type":"object","properties":{"cmd":{"type":"string"}}}}
    ]);
    request["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"take a screenshot and read the notes"}]},
        {"type":"function_call","call_id":"toolu_a","name":"view_image","arguments":"{\"path\":\"clipboard.png\"}"},
        {"type":"function_call","call_id":"toolu_b","name":"exec_command","arguments":"{\"cmd\":\"pwd\"}"},
        {"type":"function_call_output","call_id":"toolu_a","output":[
            {"type":"input_image","image_url":image}
        ]},
        {"type":"function_call_output","call_id":"toolu_b","output":"/tmp"}
    ]);
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();
    let upstream = requests.lock().unwrap();
    let messages = upstream[0]["messages"].as_array().unwrap();
    let assistant = messages
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    assert_eq!(
        assistant["content"].as_array().map(Vec::len),
        Some(2),
        "{assistant}"
    );
    let turn = messages
        .iter()
        .find(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_array()
                    .and_then(|content| content.first())
                    .is_some_and(|block| block["type"] == "tool_result")
        })
        .unwrap();
    let parts = turn["content"].as_array().unwrap();
    assert_eq!(parts[0]["type"], "tool_result", "{turn}");
    assert_eq!(parts[0]["tool_use_id"], "toolu_a", "{turn}");
    assert_eq!(parts[1]["type"], "tool_result", "{turn}");
    assert_eq!(parts[1]["tool_use_id"], "toolu_b", "{turn}");
    assert_eq!(parts[2]["type"], "image", "{turn}");
    assert_eq!(parts.len(), 3, "{turn}");
}

#[tokio::test]
async fn responses_parallel_tool_results_keep_resize_notice_after_results() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let mut request = responses_request();
    let notice = "<image_resize_notice>Image 1 of 1 in the preceding tool output was resized from 32x32 to 16x16 pixels.</image_resize_notice>";
    request["tools"].as_array_mut().unwrap().push(json!({
        "type":"function","name":"view_image","parameters":{"type":"object"}
    }));
    request["input"].as_array_mut().unwrap().extend([
        json!({"type":"function_call","call_id":"toolu_image","name":"view_image","arguments":"{}"}),
        json!({"type":"function_call","call_id":"toolu_notes","name":"exec_command","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"toolu_image","output":[
            {"type":"input_image","image_url":png_data_url(16, 16)}
        ]}),
        json!({"type":"message","role":"developer","content":[{"type":"input_text","text":notice}]}),
        json!({"type":"function_call_output","call_id":"toolu_notes","output":"notes"}),
        json!({"type":"message","role":"user","content":"compare the screenshot with the notes"}),
    ]);

    let client = reqwest::Client::new();
    let send = |request: &Value| {
        client
            .post(format!("{gateway_url}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(request)
            .send()
    };
    for explicit_type in [true, false] {
        if !explicit_type {
            for item in request["input"].as_array_mut().unwrap() {
                if item["type"] == "message" {
                    item.as_object_mut().unwrap().remove("type");
                }
            }
        }

        let response = send(&request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .text()
                .await
                .unwrap()
                .contains("response.completed")
        );

        let recorded = requests.lock().unwrap();
        let upstream = recorded.last().unwrap();
        let messages = upstream["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert_eq!(messages[1]["content"][0]["id"], "toolu_image");
        assert_eq!(messages[1]["content"][1]["id"], "toolu_notes");
        assert_eq!(messages[2]["role"], "user");
        let turn = messages[2]["content"].as_array().unwrap();
        let types: Vec<_> = turn.iter().map(|block| block["type"].as_str()).collect();
        assert_eq!(
            types,
            [
                Some("tool_result"),
                Some("tool_result"),
                Some("image"),
                Some("text"),
                Some("text"),
            ],
            "{turn:?}"
        );
        assert_eq!(turn[0]["tool_use_id"], "toolu_image");
        assert_eq!(turn[1]["tool_use_id"], "toolu_notes");
        assert_eq!(turn[1]["content"], "notes");
        assert_eq!(turn[3]["text"], notice);
        assert_eq!(turn[4]["text"], "compare the screenshot with the notes");
        assert_eq!(upstream["system"][0]["text"], "You are Codex.");
        assert_eq!(upstream["system"][1]["text"], "dev rules");
    }

    request["input"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":"comparison complete"}),
        json!({"role":"user","content":"check again"}),
    ]);
    let response = send(&request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );
    let upstream = requests.lock().unwrap();
    let replay = &upstream.last().unwrap()["messages"][2]["content"];
    assert_eq!(replay.as_array().map(Vec::len), Some(4), "{replay}");
    assert_eq!(replay[0]["tool_use_id"], "toolu_image");
    assert_eq!(replay[1]["tool_use_id"], "toolu_notes");
    assert_eq!(replay[2]["text"], notice);
    assert_eq!(replay[3]["text"], "compare the screenshot with the notes");
}

#[tokio::test]
async fn responses_parallel_tool_results_keep_media_with_client_search_output() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let mut request = responses_request();
    request["tools"] = json!([
        {"type":"function","name":"view_image","parameters":{"type":"object"}},
        {"type":"tool_search","execution":"client","parameters":{"type":"object"}},
    ]);
    request["input"].as_array_mut().unwrap().extend([
        json!({"type":"function_call","call_id":"toolu_image","name":"view_image","arguments":"{}"}),
        json!({"type":"tool_search_call","call_id":"toolu_search","execution":"client","arguments":{"query":"notes"}}),
        json!({"type":"function_call_output","call_id":"toolu_image","output":[
            {"type":"input_image","image_url":png_data_url(16, 16)}
        ]}),
        json!({"type":"tool_search_output","call_id":"toolu_search","execution":"client","status":"completed","tools":[]}),
    ]);

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );

    let upstream = &requests.lock().unwrap()[0];
    let turn = &upstream["messages"][2]["content"];
    assert_eq!(turn.as_array().map(Vec::len), Some(3), "{turn}");
    assert_eq!(turn[0]["tool_use_id"], "toolu_image");
    assert_eq!(turn[1]["tool_use_id"], "toolu_search");
    assert_eq!(turn[1]["content"], "[]");
    assert_eq!(turn[2]["type"], "image", "{turn}");
}

#[tokio::test]
async fn chat_keeps_parallel_results_together_across_resize_notices_and_replay() {
    let (upstream, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let notice = "<image_resize_notice>Resized from 32x32 to 16x16.</image_resize_notice>";
    let mut request = json!({
        "model":"gpt-5.6-sol-custom","stream":true,
        "input":[
            {"role":"user","content":"compare"},
            {"type":"reasoning","content":[{"type":"reasoning_text","text":"compare both"}]},
            {"type":"function_call","call_id":"notes","name":"read_file","arguments":"{}"},
            {"type":"function_call","call_id":"img","name":"view_image","arguments":"{}"},
            {"type":"function_call_output","call_id":"img","output":[
                {"type":"input_image","image_url":png_data_url(16,16)}
            ]},
            {"role":"developer","content":[{"type":"input_text","text":notice}]},
            {"type":"message","role":"system","content":"check the title"},
            {"type":"function_call_output","call_id":"notes","output":"notes text"},
            {"role":"user","content":"what changed?"}
        ]
    });
    for replay in [false, true] {
        if replay {
            request["input"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":"title changed"}),
                json!({"role":"user","content":"check again"}),
            ]);
        }
        let response = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .text()
                .await
                .unwrap()
                .contains("response.completed")
        );
        let sent = requests.lock().unwrap();
        let messages = sent.last().unwrap()["messages"].as_array().unwrap();
        assert_eq!(messages[0]["content"], "compare");
        assert_eq!(messages[1]["reasoning_content"], "compare both");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "notes");
        assert_eq!(messages[1]["tool_calls"][1]["id"], "img");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "img");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "notes");
        assert_eq!(messages[3]["content"], "notes text");
        let notice_at = if replay {
            assert_eq!(messages.len(), 9);
            assert_eq!(messages[2]["content"], TOOL_IMAGE_PLACEHOLDER);
            assert_eq!(messages[8]["content"], "check again");
            4
        } else {
            assert_eq!(messages.len(), 8);
            assert_eq!(messages[4]["role"], "user");
            assert_eq!(messages[4]["content"][1]["type"], "image_url");
            5
        };
        assert_eq!(messages[notice_at]["role"], "system");
        assert_eq!(messages[notice_at]["content"][0]["text"], notice);
        assert_eq!(messages[notice_at + 1]["content"], "check the title");
        assert_eq!(messages[notice_at + 2]["content"], "what changed?");
    }
}

#[tokio::test]
async fn chat_keeps_notices_in_place_for_incomplete_or_mismatched_tool_results() {
    let (upstream, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    // The mock records even invalid exchanges. Neither a duplicate nor a
    // result beyond a new turn or checkpoint can complete the original batch.
    for (id, boundary) in [
        ("a", None),
        ("other", None),
        ("b", Some(json!({"role":"user","content":"new turn"}))),
        ("b", Some(json!({"role":"assistant","content":"new reply"}))),
        (
            "b",
            Some(json!({"type":"reasoning","id":"rs_1","summary":[]})),
        ),
        (
            "b",
            Some(json!({"type":"web_search_call","id":"ws_1","status":"completed"})),
        ),
        (
            "b",
            Some(json!({"type":"tool_search_output","execution":"server","tools":[]})),
        ),
        (
            "b",
            Some(json!({"type":"compaction","encrypted_content":"opaque"})),
        ),
    ] {
        let mut input = vec![
            json!({"type":"function_call","call_id":"a","name":"read","arguments":"{}"}),
            json!({"type":"function_call","call_id":"b","name":"read","arguments":"{}"}),
            json!({"role":"developer","content":"keep here"}),
            json!({"type":"function_call_output","call_id":"a","output":"first"}),
        ];
        if let Some(boundary) = boundary {
            input.push(boundary);
        }
        input.push(json!({"type":"function_call_output","call_id":id,"output":"second"}));
        let response = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&json!({"model":"gpt-5.6-sol-custom","stream":true,"input":input}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .text()
                .await
                .unwrap()
                .contains("response.completed")
        );
        let sent = requests.lock().unwrap();
        let messages = sent.last().unwrap()["messages"].as_array().unwrap();
        assert_eq!(messages[1]["role"], "system");
        assert_eq!(messages[1]["content"], "keep here");
        assert_eq!(messages[2]["tool_call_id"], "a");
        assert_eq!(messages.last().unwrap()["tool_call_id"], id);
    }
}

#[tokio::test]
async fn responses_does_not_pull_a_late_tool_result_into_an_incomplete_turn() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let mut request = responses_request();
    request["input"].as_array_mut().unwrap().extend([
        json!({"type":"function_call","call_id":"toolu_a","name":"exec_command","arguments":"{}"}),
        json!({"type":"function_call","call_id":"toolu_b","name":"exec_command","arguments":"{}"}),
        json!({"type":"function_call","call_id":"toolu_late","name":"exec_command","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"toolu_a","output":"first"}),
        json!({"type":"message","role":"developer","content":"partial results"}),
        json!({"type":"function_call_output","call_id":"toolu_b","output":"second"}),
        json!({"type":"message","role":"assistant","content":"starting a separate turn"}),
        json!({"type":"function_call_output","call_id":"toolu_late","output":"too late"}),
    ]);

    // The mock records the wire request even when the client input is incomplete.
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();

    let upstream = &requests.lock().unwrap()[0];
    let messages = upstream["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 5, "{messages:?}");
    let turn = messages[2]["content"].as_array().unwrap();
    assert_eq!(turn.len(), 3, "{turn:?}");
    assert_eq!(turn[0]["tool_use_id"], "toolu_a");
    assert_eq!(turn[1]["text"], "partial results");
    assert_eq!(turn[2]["tool_use_id"], "toolu_b");
    assert_eq!(messages[3]["role"], "assistant");
    assert_eq!(messages[4]["content"][0]["tool_use_id"], "toolu_late");
}

/// A host that caps output at 262144 tokens rejects larger budgets with a
/// message naming its ceiling, as Baidu OneAPI does for GLM-5.3.
async fn spawn_output_limited_upstream() -> (String, Arc<Mutex<Vec<u64>>>) {
    let budgets = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&budgets);
    let app = Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let seen = Arc::clone(&seen);
            async move {
                let max_tokens = body["max_tokens"].as_u64().unwrap();
                seen.lock().unwrap().push(max_tokens);
                if max_tokens > 262_144 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"type":"invalid_request_error",
                            "message": format!("Range of max_tokens should be [1, 262144], got {max_tokens}")}})),
                    )
                        .into_response();
                }
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(text_sse()))
                    .unwrap()
            }
        }),
    );
    (spawn_router(app).await, budgets)
}

#[tokio::test]
async fn learns_the_provider_output_limit_when_the_default_budget_is_rejected() {
    let (upstream_url, budgets) = spawn_output_limited_upstream().await;
    let mut config = test_config(upstream_url);
    config.default_max_tokens = 512_000;
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    for _ in 0..2 {
        let response = client
            .post(format!("{gateway_url}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&responses_request())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.text().await.unwrap();
    }
    assert_eq!(*budgets.lock().unwrap(), [512_000, 262_144, 262_144]);

    let mut explicit = responses_request();
    explicit["max_output_tokens"] = json!(300_000);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&explicit)
        .send()
        .await
        .unwrap();
    assert!(
        !response.status().is_success(),
        "explicit client limits are never rewritten"
    );
    assert_eq!(budgets.lock().unwrap().last(), Some(&300_000));
}

#[tokio::test]
async fn uses_provider_model_output_limit_before_sending() {
    let (upstream_url, budgets) = spawn_output_limited_upstream().await;
    let mut config = test_config(upstream_url);
    config.default_max_tokens = codex_mixin::config::DEFAULT_MAX_OUTPUT_TOKENS;
    config.providers[0].cached_models[0].max_output_tokens = Some(131_072);
    let gateway_url = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&responses_request())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(*budgets.lock().unwrap(), [131_072]);
}

#[tokio::test]
async fn responses_allowed_tools_limits_each_translated_provider_before_renaming() {
    let client = reqwest::Client::new();
    for (protocol, path) in [
        (ProviderProtocol::AnthropicMessages, "/v1/messages"),
        (ProviderProtocol::OpenAiChat, "/chat/completions"),
        (
            ProviderProtocol::GoogleGemini,
            "/v1beta/models/{model}:streamGenerateContent",
        ),
    ] {
        let (url, requests) = match protocol {
            ProviderProtocol::AnthropicMessages => spawn_mock_upstream(MockMode::Text).await,
            ProviderProtocol::OpenAiChat => spawn_mock_openai_chat().await,
            ProviderProtocol::GoogleGemini => spawn_mock_gemini().await,
            _ => unreachable!(),
        };
        let mut config = test_config(url);
        config.providers[0].protocol = protocol;
        config.providers[0].api_path = path.to_owned();
        let gateway = spawn_gateway_with_config(config).await;
        let mut body = responses_request();
        body["parallel_tool_calls"] = json!(false);
        body["tools"] = json!([
            {"type":"function","name":"read"},
            {"type":"namespace","name":"books","tools":[
                {"type":"function","name":"read","description":"Read one book"},
                {"type":"function","name":"write"}
            ]},
            {"type":"function","name":"list_books"},
            {"type":"tool_search","execution":"client"}
        ]);
        for mode in ["auto", "required"] {
            body["tool_choice"] = json!({"type":"allowed_tools","mode":mode,"tools":[
                {"type":"function","name":"list_books"},
                {"type":"function","namespace":"books","name":"read"}
            ]});
            let response = client
                .post(format!("{gateway}/v1/responses"))
                .bearer_auth("gateway-key")
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = response.status();
            let stream = response.text().await.unwrap();
            assert_eq!(status, StatusCode::OK, "{protocol:?}: {stream}");
            assert!(
                stream.contains("response.completed"),
                "{protocol:?}: {stream}"
            );
            let recorded = requests.lock().unwrap();
            let sent = recorded.last().unwrap();
            let declarations = match protocol {
                ProviderProtocol::AnthropicMessages => {
                    let choice = if mode == "required" { "any" } else { "auto" };
                    assert_eq!(
                        sent["tool_choice"],
                        json!({"type":choice,"disable_parallel_tool_use":true})
                    );
                    &sent["tools"]
                }
                ProviderProtocol::OpenAiChat => {
                    assert_eq!(sent["tool_choice"], mode);
                    assert_eq!(sent["parallel_tool_calls"], false);
                    &sent["tools"]
                }
                ProviderProtocol::GoogleGemini => {
                    assert_eq!(sent["tools"].as_array().unwrap().len(), 1);
                    if mode == "required" {
                        assert_eq!(sent["toolConfig"]["functionCallingConfig"]["mode"], "ANY");
                    } else {
                        assert!(sent.get("toolConfig").is_none());
                    }
                    &sent["tools"][0]["functionDeclarations"]
                }
                _ => unreachable!(),
            };
            let names: Vec<_> = declarations
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| {
                    tool.get("function").unwrap_or(tool)["name"]
                        .as_str()
                        .unwrap()
                })
                .collect();
            assert_eq!(names, ["books__read", "list_books"], "{protocol:?}: {sent}");
        }
        assert_eq!(requests.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn responses_rejects_unrepresentable_allowed_tools_before_forwarding() {
    let (url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway(url).await;
    let client = reqwest::Client::new();
    let mut body = responses_request();
    body["tools"] = json!([
        {"type":"function","name":"read"},
        {"type":"function","name":"later","defer_loading":true},
        {"type":"function","name":"web_search"}
    ]);
    for (mode, selectors) in [
        ("auto", json!([])),
        ("sometimes", json!([{"type":"function","name":"read"}])),
        (
            "auto",
            json!([{"type":"function","name":"read","namespace":"books"}]),
        ),
        (
            "required",
            json!([{"type":"function","name":"read"},{"type":"function","name":"later"}]),
        ),
        (
            "required",
            json!([{"type":"function","name":"read","extension":true}]),
        ),
        ("auto", json!([{"type":"web_search"}])),
        ("required", json!([{"type":"function","name":"web_search"}])),
    ] {
        body["tool_choice"] = json!({"type":"allowed_tools","mode":mode,"tools":selectors});
        let response = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{selectors}");
    }
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn maps_stable_session_to_anthropic_metadata() {
    let upstream_url = spawn_session_required_upstream().await;
    let mut config = test_config(upstream_url);
    configure_baidu_policy(&mut config);
    let gateway_url = spawn_gateway_with_config(config).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("session-id", "stable-session")
        .json(&responses_request())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn configuration_updates_apply_before_translating_custom_requests() {
    for protocol in [
        ProviderProtocol::AnthropicMessages,
        ProviderProtocol::OpenAiChat,
        ProviderProtocol::GoogleGemini,
    ] {
        let (upstream_url, requests) = match protocol {
            ProviderProtocol::AnthropicMessages => spawn_mock_upstream(MockMode::Text).await,
            ProviderProtocol::OpenAiChat => spawn_mock_openai_chat().await,
            ProviderProtocol::GoogleGemini => spawn_mock_gemini().await,
            _ => unreachable!(),
        };
        let mut config = test_config(upstream_url);
        configure_baidu_policy(&mut config);
        config.thinking_mode = ThinkingMode::Auto;
        config.providers[0].cached_models[0].supports_thinking = Some(true);
        match protocol {
            ProviderProtocol::AnthropicMessages => {}
            ProviderProtocol::OpenAiChat => {
                configure_openai_chat(&mut config, "/chat/completions");
                configure_model_protocol(
                    &mut config,
                    "DeepSeek-V4-Flash",
                    protocol,
                    "/chat/completions",
                );
            }
            ProviderProtocol::GoogleGemini => {
                config.providers[0].protocol = protocol;
                config.providers[0].api_path =
                    "/v1beta/models/{model}:streamGenerateContent".to_owned();
                configure_model_protocol(
                    &mut config,
                    "DeepSeek-V4-Flash",
                    protocol,
                    "/v1beta/models/{model}:streamGenerateContent",
                );
            }
            _ => unreachable!(),
        }
        let gateway = spawn_gateway_with_config(config).await;
        let format = json!({
            "type":"json_schema", "name":"answer", "strict":true,
            "schema":{"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false}
        });
        let body = json!({
            "model":"DeepSeek-V4-Flash-custom", "stream":true,
            "reasoning":{"effort":"low","summary":"auto"},
            "text":{"format":{"type":"text"},"verbosity":"low"},
            "input":[
                {"type":"message","role":"user","content":"first turn"},
                {"type":"configuration_update","id":"cu-1","reasoning":{"effort":"high"},"text":{"format":format}},
                {"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"working"}]},
                {"type":"configuration_update","id":"cu-2","reasoning":{"effort":"max"}},
                {"type":"message","role":"user","content":"return the answer"}
            ]
        });
        let response = reqwest::Client::new()
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let stream = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{protocol:?}: {stream}");
        assert!(
            stream.contains("response.completed"),
            "{protocol:?}: {stream}"
        );

        let mut request = format!("{}/v1/responses", gateway.replacen("http://", "ws://", 1))
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
        let (mut socket, _) = connect_async(request).await.unwrap();
        let mut websocket_body = body.clone();
        websocket_body["type"] = json!("response.create");
        socket
            .send(WsMessage::Text(websocket_body.to_string().into()))
            .await
            .unwrap();
        let frames = websocket_response_frames(&mut socket).await;
        assert!(
            frames
                .iter()
                .any(|frame| frame.contains("\"type\":\"response.completed\"")),
            "{protocol:?}: {frames:?}"
        );
        socket.close(None).await.unwrap();

        let recorded = requests.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2, "{protocol:?}: {recorded:?}");
        for sent in recorded.iter() {
            assert!(!sent.to_string().contains("configuration_update"), "{sent}");
            match protocol {
                ProviderProtocol::AnthropicMessages => {
                    assert_eq!(sent["output_config"]["effort"], "max");
                    assert_eq!(sent["output_config"]["format"]["schema"], format["schema"]);
                }
                ProviderProtocol::OpenAiChat => {
                    assert_eq!(sent["reasoning_effort"], "max");
                    assert_eq!(
                        sent["response_format"]["json_schema"]["schema"],
                        format["schema"]
                    );
                }
                ProviderProtocol::GoogleGemini => {
                    assert_eq!(
                        sent["generationConfig"]["thinkingConfig"]["thinkingBudget"],
                        16384
                    );
                    assert_eq!(
                        sent["generationConfig"]["responseMimeType"],
                        "application/json"
                    );
                    assert_eq!(
                        sent["generationConfig"]["responseJsonSchema"],
                        format["schema"]
                    );
                }
                _ => unreachable!(),
            }
        }
        for effort in [Value::Null, json!("none"), json!("ultra")] {
            let mut expected = body.clone();
            expected["reasoning"]["effort"] = effort.clone();
            expected["text"]["format"] = json!({"type":"text"});
            expected["input"] = json!([{"type":"message","role":"user","content":"continue"}]);
            let mut updated = expected.clone();
            updated["reasoning"]["effort"] = json!("low");
            updated["text"]["format"] = format.clone();
            updated["input"].as_array_mut().unwrap().insert(
                0,
                json!({"type":"configuration_update","reasoning":{"effort":effort},"text":{"format":{"type":"text"}}}),
            );
            for request in [&expected, &updated] {
                let response = reqwest::Client::new()
                    .post(format!("{gateway}/v1/responses"))
                    .bearer_auth("gateway-key")
                    .json(request)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let stream = response.text().await.unwrap();
                assert!(stream.contains("response.completed"), "{stream}");
            }
            let sent = requests.lock().unwrap();
            for field in [
                "thinking",
                "output_config",
                "reasoning_effort",
                "response_format",
                "generationConfig",
            ] {
                assert_eq!(
                    sent[sent.len() - 1][field],
                    sent[sent.len() - 2][field],
                    "{protocol:?} reset {field}"
                );
            }
        }
        let before_invalid = requests.lock().unwrap().len();
        for item in [
            json!({"type":"configuration_update"}),
            json!({"type":"configuration_update","reasoning":"high"}),
            json!({"type":"configuration_update","reasoning":{"effort":"invalid"}}),
            json!({"type":"configuration_update","text":{"format":{"type":"json_schema"}}}),
            json!({"type":"configuration_update","text":{"format":{"type":"unknown"}}}),
            json!({"type":"unknown_new_item"}),
        ] {
            let mut invalid = body.clone();
            invalid["input"] = json!([item, {"type":"message","role":"user","content":"continue"}]);
            let response = reqwest::Client::new()
                .post(format!("{gateway}/v1/responses"))
                .bearer_auth("gateway-key")
                .json(&invalid)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{protocol:?}");
        }
        assert_eq!(requests.lock().unwrap().len(), before_invalid);
    }
}

#[tokio::test]
async fn configuration_updates_preserve_native_responses_history_and_prefix() {
    for official in [false, true] {
        let (mut config, requests, _, _home) = mock_official_gateway_config(
            OfficialWebSocketBehavior::Persistent,
            Duration::from_secs(5),
        )
        .await;
        let model = if official {
            "gpt-5.6-sol"
        } else {
            let (url, recorded) = spawn_baidu_protocol_upstream().await;
            config.providers[0].base_url = url;
            configure_baidu_policy(&mut config);
            configure_custom_headers_from_env(&mut config);
            config.providers[0].model_source = ProviderModelSource::BaiduOneApi;
            configure_model_protocol(
                &mut config,
                "gpt-5.6-sol",
                ProviderProtocol::OpenAiResponses,
                "/v1/responses",
            );
            // The same original item list must reach a native custom provider.
            let gateway = spawn_gateway_with_config(config).await;
            let body = json!({
                "model":"gpt-5.6-sol-custom","stream":true,
                "reasoning":{"effort":"low"},
                "input":[
                    {"type":"configuration_update","reasoning":{"effort":"max"}},
                    {"type":"message","role":"user","content":"hi"}
                ]
            });
            let response = reqwest::Client::new()
                .post(format!("{gateway}/v1/responses"))
                .bearer_auth("gateway-key")
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = response.status();
            let stream = response.text().await.unwrap();
            assert_eq!(status, StatusCode::OK, "{stream}");
            assert!(stream.contains("response.completed"), "{stream}");
            let sent = recorded.lock().unwrap();
            assert_eq!(sent[0]["body"]["input"], body["input"], "{sent:?}");
            assert_eq!(sent[0]["body"]["reasoning"], body["reasoning"]);
            continue;
        };
        let gateway = spawn_gateway_with_config(config).await;
        let body = json!({
            "model":model,"stream":true,"reasoning":{"effort":"low"},
            "input":[
                {"type":"configuration_update","reasoning":{"effort":"max"}},
                {"type":"message","role":"user","content":"hi"}
            ]
        });
        let response = reqwest::Client::new()
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let stream = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{stream}");
        assert!(stream.contains("response.completed"), "{stream}");
        let sent = requests.lock().unwrap();
        assert_eq!(sent[0]["input"], body["input"]);
        assert_eq!(sent[0]["reasoning"], body["reasoning"]);
    }
}

#[tokio::test]
async fn routes_baidu_models_with_per_model_reasoning_capabilities() {
    let (upstream_url, requests) = spawn_baidu_protocol_upstream().await;
    let mut config = test_config(upstream_url);
    configure_baidu_policy(&mut config);
    configure_custom_headers_from_env(&mut config);
    config.providers[0].model_source = ProviderModelSource::BaiduOneApi;
    configure_model_protocol(
        &mut config,
        "gpt-5.6-sol",
        ProviderProtocol::OpenAiResponses,
        "/v1/responses",
    );
    config.thinking_mode = ThinkingMode::Auto;
    config.providers[0]
        .cached_models
        .iter_mut()
        .find(|model| model.id == "DeepSeek-V4-Flash")
        .unwrap()
        .supports_thinking = Some(true);
    config.providers[0].cached_models.push(ProviderModel {
        id: "Claude Opus 4.6".to_owned(),
        supports_thinking: Some(true),
        ..ProviderModel::default()
    });
    config.providers[0]
        .selected_models
        .push("Claude Opus 4.6".to_owned());
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    let mut gpt_request = responses_request();
    gpt_request["model"] = json!("gpt-5.6-sol-custom");
    gpt_request["reasoning"] = json!({"effort": "ultra"});
    let gpt_response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&gpt_request)
        .send()
        .await
        .unwrap();
    assert_eq!(gpt_response.status(), StatusCode::OK);
    assert!(
        gpt_response
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );

    let mut opus_request = responses_request();
    opus_request["model"] = json!("Claude Opus 4.6-custom");
    opus_request["reasoning"] = json!({"effort": "ultra"});
    let opus_response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&opus_request)
        .send()
        .await
        .unwrap();
    assert_eq!(opus_response.status(), StatusCode::OK);
    assert!(
        opus_response
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );

    let mut deepseek_request = responses_request();
    deepseek_request["reasoning"] = json!({"effort": "ultra"});
    let deepseek_response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&deepseek_request)
        .send()
        .await
        .unwrap();
    assert_eq!(deepseek_response.status(), StatusCode::OK);
    assert!(
        deepseek_response
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );

    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let responses_request = requests
        .iter()
        .find(|request| request["path"] == "/v1/responses")
        .unwrap();
    assert_eq!(responses_request["body"]["model"], "gpt-5.6-sol");
    assert_eq!(responses_request["body"]["reasoning"]["effort"], "max");
    assert!(responses_request["anthropic_version"].is_null());
    let messages_request = requests
        .iter()
        .find(|request| {
            request["path"] == "/v1/messages" && request["body"]["model"] == "Claude Opus 4.6"
        })
        .unwrap();
    assert_eq!(messages_request["body"]["model"], "Claude Opus 4.6");
    assert_eq!(messages_request["body"]["thinking"]["type"], "adaptive");
    assert_eq!(messages_request["body"]["output_config"]["effort"], "max");
    assert_eq!(messages_request["anthropic_version"], "2023-06-01");

    let deepseek_request = requests
        .iter()
        .find(|request| {
            request["path"] == "/v1/messages" && request["body"]["model"] == "DeepSeek-V4-Flash"
        })
        .unwrap();
    assert_eq!(deepseek_request["body"]["thinking"]["type"], "adaptive");
    assert_eq!(deepseek_request["body"]["output_config"]["effort"], "max");
}

#[tokio::test]
async fn forked_baidu_subagent_keeps_parent_affinity_and_replays_undecryptable_history() {
    let (upstream_url, requests) = spawn_baidu_protocol_upstream().await;
    let mut config = test_config(upstream_url);
    configure_baidu_policy(&mut config);
    configure_custom_headers_from_env(&mut config);
    config.providers[0].model_source = ProviderModelSource::BaiduOneApi;
    configure_model_protocol(
        &mut config,
        "gpt-5.6-sol",
        ProviderProtocol::OpenAiResponses,
        "/v1/responses",
    );
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    let mut parent = responses_request();
    parent["model"] = json!("gpt-5.6-sol-custom");
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("thread-id", "parent-thread")
        .json(&parent)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );

    // The forked child replays the parent's reasoning, which this upstream
    // account cannot decrypt.
    let mut child = parent.clone();
    child["input"].as_array_mut().unwrap().extend([
        json!({"type":"reasoning","id":"rs_parent","summary":[],"encrypted_content":"gAAAAA-foreign-account"}),
        json!({"type":"function_call","call_id":"call_1","name":"exec_command","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"call_1","output":[{"type":"encrypted_content","encrypted_content":"gAAAAA-foreign-account"}]}),
    ]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("thread-id", "child-thread")
        .header("x-codex-parent-thread-id", "parent-thread")
        .header("x-openai-subagent", "collab_spawn")
        .json(&child)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );

    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let parent_key = requests[0]["x_hash_key"].as_str().unwrap();
    assert!(
        requests
            .iter()
            .all(|request| request["x_hash_key"] == parent_key)
    );
    let retried = requests[2]["body"]["input"].as_array().unwrap();
    assert!(retried.iter().all(|item| item["type"] != "reasoning"));
    let output = retried
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    assert!(output["output"].is_string());
}

#[tokio::test]
async fn rewrites_named_unpaired_function_output_for_responses_provider() {
    let (upstream_url, requests) = spawn_baidu_protocol_upstream().await;
    let mut config = test_config(upstream_url);
    configure_custom_headers_from_env(&mut config);
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    let gateway_url = spawn_gateway_with_config(config).await;
    let mut request = responses_request();
    request["model"] = json!("gpt-5.6-sol-custom");
    request["input"] = json!([{
        "type": "function_call_output",
        "name": "send_message_to_thread",
        "namespace": "codex_app",
        "output": "Start a delegated turn."
    }]);

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    let status = response.status();
    let response_body = response.text().await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "unexpected response: {response_body}"
    );
    {
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(
            captured[0]["body"]["input"],
            json!([{
                "type": "message",
                "role": "user",
                "content": "Start a delegated turn."
            }])
        );
    }

    let websocket_url = gateway_url.replacen("http://", "ws://", 1);
    let mut websocket_request = format!("{websocket_url}/v1/responses")
        .into_client_request()
        .unwrap();
    websocket_request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    let (mut socket, _) = connect_async(websocket_request).await.unwrap();
    socket
        .send(WsMessage::Text(
            json!({
                "type": "response.create",
                "model": "gpt-5.6-sol-custom",
                "input": [{
                    "type": "function_call_output",
                    "name": "send_message_to_thread",
                    "namespace": "codex_app",
                    "output": "Resume a delegated turn."
                }]
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    let frames = websocket_response_frames(&mut socket).await.join("\n");
    assert!(frames.contains("\"type\":\"response.completed\""));
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[1]["body"]["input"],
        json!([{
            "type": "message",
            "role": "user",
            "content": "Resume a delegated turn."
        }])
    );
}

#[tokio::test]
async fn normalizes_foreign_reasoning_for_deepseek_responses_provider() {
    let (upstream_url, requests) = spawn_deepseek_reasoning_upstream().await;
    let mut config = test_config(upstream_url);
    config.providers[0].preset_id = Some("deepseek".to_owned());
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    let gateway_url = spawn_gateway_with_config(config).await;
    let foreign_reasoning = format!(
        "codex-mixin:anthropic-thinking:v1:{}",
        json!({
            "type": "thinking",
            "thinking": "I should inspect the failing build.",
            "signature": "signed-state"
        })
    );
    let mut request = responses_request();
    request["model"] = json!("DeepSeek-V4-Flash-custom");
    request["input"] = json!([
        {
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": "summary"}],
            "encrypted_content": foreign_reasoning,
            "content": []
        },
        {
            "type": "function_call",
            "call_id": "call-status",
            "name": "get_status",
            "arguments": "{\"job_id\":42}"
        },
        {
            "type": "function_call_output",
            "call_id": "call-status",
            "output": "success"
        }
    ]);

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]["input"][0],
        json!({
            "type": "reasoning",
            "content": [{
                "type": "reasoning_text",
                "text": "I should inspect the failing build."
            }]
        })
    );
}

#[tokio::test]
async fn rewrites_named_unpaired_function_output_before_anthropic_conversion() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let mut request = responses_request();
    request["input"] = json!([{
        "type": "function_call_output",
        "name": "send_message_to_thread",
        "namespace": "codex_app",
        "output": "Continue from another thread."
    }]);

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0]["messages"],
        json!([{
            "role": "user",
            "content": [{
                "type": "text",
                "text": "Continue from another thread.",
                "cache_control": {"type": "ephemeral"}
            }]
        }])
    );
}

#[tokio::test]
async fn responses_gets_required_detail_on_messages_and_gemini_user_images() {
    let (upstream, requests) = spawn_baidu_protocol_upstream().await;
    let mut config = test_config(upstream);
    configure_custom_headers_from_env(&mut config);
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let image = png_data_url(16, 16);
    let data = image.split_once(',').unwrap().1;
    let link = "https://images.example.invalid/diagram.png";
    let source = json!({"type":"base64","media_type":"image/png","data":data});
    let response = client.post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model":"Kimi-K2.7-Code-custom","max_tokens":512,"stream":true,
            "messages":[
                {"role":"user","content":"open the diagram"},
                {"role":"assistant","content":[{"type":"tool_use","id":"shot","name":"view","input":{}}]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"shot","content":[{"type":"image","source":source}]},
                    {"type":"text","text":"compare"},
                    {"type":"image","source":source},
                    {"type":"image","source":{"type":"url","url":link}}
                ]}
            ]
        }))
        .send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("event: message_stop")
    );

    let response = client
        .post(format!(
            "{gateway}/v1beta/models/Kimi-K2.7-Code-custom:streamGenerateContent?alt=sse"
        ))
        .header("x-goog-api-key", "gateway-key")
        .json(&json!({"contents":[{"role":"user","parts":[
            {"inlineData":{"mimeType":"image/png","data":data}}
        ]}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("\"finishReason\":\"STOP\"")
    );

    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 2);
    let input = &sent[0]["body"]["input"];
    assert_eq!(input[2]["call_id"], "shot");
    assert_eq!(
        input[2]["output"],
        json!([{"type":"input_image","image_url":image}])
    );
    let expected = json!({"type":"input_image","image_url":image,"detail":"auto"});
    assert_eq!(input[3]["content"][0]["text"], "compare");
    assert_eq!(input[3]["content"][1], expected);
    assert_eq!(
        input[3]["content"][2],
        json!({"type":"input_image","image_url":link,"detail":"auto"})
    );
    assert_eq!(sent[1]["body"]["input"][0]["content"][0], expected);
}

#[tokio::test]
async fn converts_anthropic_messages_for_openai_responses_models() {
    let (upstream_url, requests) = spawn_baidu_protocol_upstream().await;
    let mut config = test_config(upstream_url);
    configure_baidu_policy(&mut config);
    configure_custom_headers_from_env(&mut config);
    config.providers[0].model_source = ProviderModelSource::BaiduOneApi;
    configure_model_protocol(
        &mut config,
        "gpt-5.6-sol",
        ProviderProtocol::OpenAiResponses,
        "/v1/responses",
    );
    let gateway_url = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "gpt-5.6-sol-custom",
            "max_tokens": 1024,
            "stream": true,
            "system": "You are Claude Code.",
            "messages": [{"role": "user", "content": "say hi"}],
            "tools": [{
                "name": "exec_command",
                "description": "run shell",
                "input_schema": {"type": "object", "properties": {"cmd": {"type": "string"}}}
            }]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();

    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    let mut event_buffer = body.into_bytes();
    let events = drain_events(&mut event_buffer);
    let payloads = events
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).unwrap())
        .collect::<Vec<_>>();
    let tool_starts = payloads
        .iter()
        .filter(|payload| {
            payload["type"] == "content_block_start"
                && payload["content_block"]["type"] == "tool_use"
        })
        .collect::<Vec<_>>();
    assert_eq!(tool_starts.len(), 1);
    assert_eq!(tool_starts[0]["content_block"]["id"], "call_claude");
    assert_eq!(tool_starts[0]["content_block"]["name"], "exec_command");
    let arguments = payloads
        .iter()
        .filter(|payload| payload["delta"]["type"] == "input_json_delta")
        .filter_map(|payload| payload["delta"]["partial_json"].as_str())
        .collect::<String>();
    assert_eq!(
        serde_json::from_str::<Value>(&arguments).unwrap(),
        json!({"cmd":"pwd"})
    );
    assert!(payloads.iter().any(|payload| {
        payload["type"] == "message_delta" && payload["delta"]["stop_reason"] == "tool_use"
    }));
    assert!(
        payloads
            .iter()
            .any(|payload| payload["type"] == "message_stop")
    );

    let continuation = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "gpt-5.6-sol-custom",
            "max_tokens": 1024,
            "stream": true,
            "system": "You are Claude Code.",
            "messages": [
                {"role":"assistant","content":[{
                    "type":"tool_use",
                    "id":"call_claude",
                    "name":"exec_command",
                    "input":{"cmd":"pwd"}
                }]},
                {"role":"user","content":[{
                    "type":"tool_result",
                    "tool_use_id":"call_claude",
                    "content":"/workspace"
                }]}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(continuation.status(), StatusCode::OK);

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["path"], "/v1/responses");
    assert_eq!(requests[0]["body"]["model"], "gpt-5.6-sol");
    assert_eq!(requests[0]["body"]["instructions"], "You are Claude Code.");
    assert_eq!(requests[0]["body"]["input"][0]["role"], "user");
    assert_eq!(requests[0]["body"]["tools"][0]["name"], "exec_command");
    assert_eq!(requests[1]["body"]["input"][0]["type"], "function_call");
    assert_eq!(
        requests[1]["body"]["input"][1]["type"],
        "function_call_output"
    );
    assert_eq!(requests[1]["body"]["input"][1]["output"], "/workspace");
}

#[tokio::test]
async fn converts_anthropic_messages_for_official_models() {
    let official_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = official_requests.clone();
    let official_url = spawn_router(Router::new().route(
        "/v1/responses",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let captured = captured.clone();
            async move {
                assert_eq!(
                    headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok()),
                    Some("Bearer codex-oauth-token")
                );
                if body["store"] != false {
                    return (StatusCode::BAD_REQUEST, Json(json!({"detail":"Store must be set to false"}))).into_response();
                }
                captured.lock().unwrap().push(body.clone());
                let item = json!({
                    "id":"msg_official",
                    "type":"message",
                    "status":"completed",
                    "role":"assistant",
                    "content":[{"type":"output_text","text":"hello official","annotations":[]}]
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(format!(
                        "event: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
                        json!({"type":"response.output_item.done","output_index":0,"item":item}),
                        json!({
                            "type":"response.completed",
                            "response":{
                                "id":"resp_official",
                                "object":"response",
                                "status":"completed",
                                "model":body["model"],
                                "output":[],
                                "usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}
                            }
                        })
                    )))
                    .unwrap()
            }
        }),
    ))
    .await;
    let (custom_url, _) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(custom_url);
    config.official_responses_url = format!("{official_url}/v1/responses");
    let codex_home = tempfile::tempdir().unwrap();
    let auth_path = codex_home.path().join("auth.json");
    std::fs::write(
        &auth_path,
        r#"{"tokens":{"access_token":"codex-oauth-token","account_id":"account-1"}}"#,
    )
    .unwrap();
    config.codex_auth_path = auth_path.clone();
    config.official_selected_models = Some(vec!["gpt-5.5".to_owned()]);
    super::configure_default_official_fixture(&mut config, auth_path);
    config.gateway_client_keys.claude_desktop = Some("desktop-key".to_owned());
    let gateway_url = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model":"gpt-5.5",
            "max_tokens":1024,
            "stream":true,
            "system":"You are Claude Code.",
            "messages":[{"role":"user","content":"say hi"}]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();

    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert!(body.contains("hello official"), "{body}");
    for stream in [true, false] {
        let response = reqwest::Client::new()
            .post(format!("{gateway_url}/claude-desktop/v1/messages"))
            .bearer_auth("desktop-key")
            .json(&json!({
                "model": codex_mixin::clients::claude_desktop::route_id("gpt-5.5"),
                "max_tokens":1024,"stream":stream,
                "messages":[{"role":"user","content":"say hi"}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        if stream {
            assert!(
                response
                    .text()
                    .await
                    .unwrap()
                    .contains("event: message_stop")
            );
        } else {
            let message: Value = response.json().await.unwrap();
            assert_eq!(message["content"][0]["text"], "hello official");
        }
    }
    let alias = codex_mixin::clients::claude_desktop::route_id("gpt-5.5");
    let models: Value = reqwest::Client::new()
        .get(format!("{gateway_url}/claude-desktop/v1/models"))
        .bearer_auth("desktop-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        models["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == alias)
    );
    let detail = reqwest::Client::new()
        .get(format!("{gateway_url}/claude-desktop/v1/models/{alias}"))
        .bearer_auth("desktop-key")
        .send()
        .await
        .unwrap();
    assert_eq!(detail.status(), StatusCode::OK);
    assert_eq!(detail.json::<Value>().await.unwrap()["id"], alias);
    let requests = official_requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|body| body["store"] == false));
    assert_eq!(requests[0]["model"], "gpt-5.5");
    assert_eq!(requests[0]["instructions"], "You are Claude Code.");
}

#[tokio::test]
async fn claude_desktop_hides_official_models_without_oauth_tokens() {
    let (upstream_url, _) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    let codex_home = tempfile::tempdir().unwrap();
    let auth_path = codex_home.path().join("auth.json");
    // API-key mode: auth.json exists, but nothing can serve official models.
    std::fs::write(
        &auth_path,
        r#"{"OPENAI_API_KEY":"sk-test","auth_mode":"apikey"}"#,
    )
    .unwrap();
    config.codex_auth_path = auth_path.clone();
    config.official_selected_models = Some(vec!["gpt-5.6-terra".to_owned()]);
    super::configure_default_official_fixture(&mut config, auth_path);
    config.gateway_client_keys.claude_desktop = Some("desktop-key".to_owned());
    let gateway_url = spawn_gateway_with_config(config).await;

    let catalog: Value = reqwest::Client::new()
        .get(format!("{gateway_url}/claude-desktop/v1/models"))
        .bearer_auth("desktop-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids = catalog["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    let official_route = codex_mixin::clients::claude_desktop::route_id("gpt-5.6-terra");
    assert!(
        !ids.contains(&official_route),
        "gateway advertised {official_route} without OAuth tokens: {ids:?}"
    );
    assert_eq!(
        ids.len(),
        10,
        "only provider models should stay listed: {ids:?}"
    );
    assert!(ids.iter().all(|id| id.starts_with("claude-sonnet-mixin-")));
}

#[tokio::test]
async fn messages_array_tools_keep_unconstrained_items_on_gemini() {
    let (upstream, requests) = spawn_mock_gemini().await;
    let mut config = test_config(upstream);
    let provider = &mut config.providers[0];
    provider.protocol = ProviderProtocol::GoogleGemini;
    provider.api_path = "/v1beta/models/{model}:streamGenerateContent".to_owned();
    provider.cached_models = vec![ProviderModel {
        id: "gemini-2.5-pro".to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec!["gemini-2.5-pro".to_owned()];
    let gateway = spawn_gateway_with_config(config).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model":"gemini-2.5-pro-custom","max_tokens":1024,"stream":true,
            "messages":[{"role":"user","content":"preview the batch"}],
            "tools":[{"name":"preview","input_schema":{
                "type":"object","required":["batch"],"properties":{
                    "batch":{"type":"array","description":"Mixed values"},
                    "items":{"type":"array","items":true},
                    "matrix":{"type":"array","items":{"type":["array","null"]}},
                    "labels":{"type":"array","items":{"type":"string"}},
                    "title":{"type":"string"}
                }
            }}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("event: message_stop")
    );
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let declaration = &sent[0]["tools"][0]["functionDeclarations"][0];
    assert_eq!(declaration["name"], "preview");
    let schema = &declaration["parameters"];
    assert_eq!(schema["required"], json!(["batch"]));
    let fields = &schema["properties"];
    assert_eq!(
        fields["batch"],
        json!({"type":"array","description":"Mixed values","items":{}})
    );
    assert_eq!(fields["items"]["items"], json!({}));
    assert_eq!(
        fields["matrix"]["items"],
        json!({"type":"array","nullable":true,"items":{}})
    );
    assert_eq!(fields["labels"]["items"], json!({"type":"string"}));
    assert_eq!(fields["title"], json!({"type":"string"}));
}

#[tokio::test]
async fn converts_anthropic_messages_for_openai_chat_models() {
    let (upstream_url, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream_url);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let request = json!({
        "model": "gpt-5.6-sol-custom",
        "max_tokens": 1024,
        "stream": true,
        "system": "You are Claude Code.",
        "messages": [{"role": "user", "content": "say hi"}]
    });

    let streamed = client
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(streamed.status(), StatusCode::OK);
    let streamed = streamed.text().await.unwrap();
    assert_eq!(streamed.matches("event: content_block_start").count(), 1);
    assert!(streamed.contains("hello"), "{streamed}");
    assert!(streamed.contains(" openai"), "{streamed}");
    assert!(streamed.contains("event: message_stop"), "{streamed}");

    let mut request = request;
    request["stream"] = Value::Bool(false);
    let buffered = client
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(buffered.status(), StatusCode::OK);
    let buffered: Value = buffered.json().await.unwrap();
    assert_eq!(buffered["type"], "message");
    assert_eq!(buffered["content"][0]["text"], "hello openai");
    assert_eq!(buffered["stop_reason"], "end_turn");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["model"], "gpt-5.6-sol");
    assert_eq!(requests[0]["messages"][0]["role"], "system");
    assert_eq!(requests[0]["messages"][1]["role"], "user");
}

#[tokio::test]
async fn converts_openai_chat_tool_calls_to_anthropic_messages() {
    let (upstream_url, requests) = spawn_mock_openai_image_chat().await;
    let mut config = test_config(upstream_url);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway_url = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "gpt-5.6-sol-custom",
            "max_tokens": 1024,
            "stream": true,
            "messages": [{"role": "user", "content": "draw"}],
            "tools": [{
                "name": "image_gen__imagegen",
                "description": "draw image",
                "input_schema": {"type": "object", "properties": {"prompt": {"type": "string"}}}
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert_eq!(body.matches("\"type\":\"tool_use\"").count(), 1, "{body}");
    assert!(body.contains("image_gen__imagegen"), "{body}");
    assert!(body.contains("input_json_delta"), "{body}");
    assert!(body.contains("\"stop_reason\":\"tool_use\""), "{body}");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]["tools"][0]["function"]["name"],
        "image_gen__imagegen"
    );
}

#[tokio::test]
async fn maps_compaction_style_request_without_tools() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "Claude Sonnet 5-custom",
            "stream": true,
            "instructions": "Summarize the conversation for continuation.",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"first user turn"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"first assistant turn"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"compress now"}]}
            ],
            "tools": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("response.completed"));

    let upstream_request = requests.lock().unwrap()[0].clone();
    assert_eq!(upstream_request["model"], "Claude Sonnet 5");
    assert_eq!(
        upstream_request["system"][0]["text"],
        "Summarize the conversation for continuation."
    );
    assert_eq!(upstream_request["messages"].as_array().unwrap().len(), 3);
    assert_eq!(upstream_request["messages"][1]["role"], "assistant");
    assert!(upstream_request.get("tools").is_none());
}

#[tokio::test]
async fn ignores_compaction_trigger_for_custom_responses() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "Claude Sonnet 5-custom",
            "stream": true,
            "input": [
                {"type":"compaction_trigger","id":"ct_1"},
                {"type":"message","role":"user","content":[
                    {"type":"input_text","text":"continue after compaction"}
                ]}
            ]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["messages"].as_array().unwrap().len(), 1);
    assert_eq!(requests[0]["messages"][0]["role"], "user");
}

#[tokio::test]
async fn locally_handles_v2_compaction_trigger_for_custom_responses() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "Claude Sonnet 5-custom",
            "stream": true,
            "input": [
                {"type":"message","role":"user","content":[
                    {"type":"input_text","text":"fix the parser"}
                ]},
                {"type":"message","role":"assistant","content":[
                    {"type":"output_text","text":"The parser fix is complete."}
                ]},
                {"type":"compaction_trigger"}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let mut encoded = response.bytes().await.unwrap().to_vec();
    let completed_items = drain_events(&mut encoded)
        .into_iter()
        .filter(|event| event.event.as_deref() == Some("response.output_item.done"))
        .map(|event| serde_json::from_str::<Value>(&event.data).unwrap()["item"].clone())
        .collect::<Vec<_>>();
    assert_eq!(completed_items.len(), 1);
    assert_eq!(completed_items[0]["type"], "compaction");
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn locally_compacts_custom_provider_and_replays_across_models() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{gateway_url}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "Claude Sonnet 5-custom",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"fix the parser"}]},
                {"type":"function_call","call_id":"call-1","name":"exec_command","arguments":"{\"cmd\":\"cargo test\"}"},
                {"type":"function_call_output","call_id":"call-1","output":"all tests passed"},
                {"type":"reasoning","encrypted_content":"sensitive reasoning"},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"The parser fix is complete."}]}
            ]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body_text = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_str(&body_text).unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["type"], "compaction");
    assert!(
        body["output"][0]["encrypted_content"]
            .as_str()
            .unwrap()
            .starts_with("codex-mixin:compaction:v1:")
    );
    assert!(requests.lock().unwrap().is_empty());

    let token = body["output"][0]["encrypted_content"].clone();
    let replay = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "DeepSeek-V4-Flash-custom",
            "stream": true,
            "input": [
                {"type":"compaction","encrypted_content":token},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    let request = requests.lock().unwrap()[0].clone();
    assert_eq!(request["model"], "DeepSeek-V4-Flash");
    assert_eq!(request["messages"][0]["role"], "user");
    let compacted = request["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(compacted.contains("fix the parser"));
    assert!(compacted.contains("The parser fix is complete."));
    assert!(!compacted.contains("cargo test"));
    assert!(!compacted.contains("all tests passed"));
    assert!(!compacted.contains("sensitive reasoning"));
}

#[tokio::test]
async fn materializes_local_compaction_before_switching_to_official_model() {
    let (upstream_url, _) = spawn_mock_upstream(MockMode::Text).await;
    let (
        official_url,
        official_requests,
        _auth_headers,
        _account_headers,
        _official_websocket_connections,
        _official_forwarded_headers,
    ) = spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let codex_home = tempfile::tempdir().unwrap();
    let auth_path = codex_home.path().join("auth.json");
    std::fs::write(
        &auth_path,
        r#"{"tokens":{"access_token":"codex-oauth-token","account_id":"account-1"}}"#,
    )
    .unwrap();
    let mut config = test_config(upstream_url);
    config.official_responses_url = format!("{official_url}/v1/responses");
    config.codex_auth_path = auth_path.clone();
    super::configure_default_official_fixture(&mut config, auth_path);
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    let compacted: Value = client
        .post(format!("{gateway_url}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "Claude Sonnet 5-custom",
            "input": [
                {"type":"message","role":"user","content":[
                    {"type":"input_text","text":"portable local context"}
                ]},
                {"type":"function_call","call_id":"call-1","name":"exec_command","arguments":"private tool arguments"},
                {"type":"function_call_output","call_id":"call-1","output":"private tool results"},
                {"type":"reasoning","encrypted_content":"private reasoning"},
                {"type":"message","role":"assistant","content":[
                    {"type":"output_text","text":"previous assistant answer"}
                ]}
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = compacted["output"][0]["encrypted_content"].clone();
    let legacy_token = legacy_compaction_token();
    let recompacted_legacy: Value = client
        .post(format!("{gateway_url}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model":"Claude Sonnet 5-custom",
            "input":[{"type":"compaction","encrypted_content":legacy_token}]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let recompacted_legacy_token = recompacted_legacy["output"][0]["encrypted_content"].clone();

    let native_checkpoint = json!({
        "type":"compaction", "id":"cmp_official", "created_by":"openai",
        "encrypted_content":"opaque-official-compaction"
    });
    for websocket in [false, true] {
        assert_compaction_replay_completes(
            &gateway_url,
            json!({
                "model": "gpt-6.1-sol",
                "stream": true,
                "input": [
                    native_checkpoint,
                    {"type":"compaction","encrypted_content":token},
                    {"type":"compaction","encrypted_content":legacy_token},
                    {"type":"message","role":"user","content":[
                        {"type":"input_text","text":"continue officially"}
                    ]}
                ]
            }),
            websocket,
            None,
        )
        .await;
    }

    let compact_response = client
        .post(format!("{gateway_url}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model":"gpt-6.1-sol", "stream":true,
            "input":[native_checkpoint, {"type":"compaction","encrypted_content":token},
                {"type":"compaction","encrypted_content":recompacted_legacy_token}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(compact_response.status(), StatusCode::OK);
    let compact_response: Value = compact_response.json().await.unwrap();
    assert_eq!(compact_response["status"], "completed");
    assert_eq!(
        compact_response["output"][0]["encrypted_content"],
        "official-opaque-token"
    );

    let requests = official_requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests.iter() {
        let input = request["input"].as_array().unwrap();
        assert_eq!(input[0], native_checkpoint);
        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[1]["role"], "user");
        let text = input[1]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("[Previous context summary]"));
        assert!(text.contains("portable local context"));
        assert!(text.contains("previous assistant answer"));
        assert_eq!(input[2]["role"], "user");
        assert!(
            input[2]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("legacy summary goal")
        );
        for omitted in [
            "private tool arguments",
            "private tool results",
            "private reasoning",
            "private legacy tool results",
        ] {
            assert!(!request.to_string().contains(omitted));
        }
        if input.len() > 3 {
            assert_eq!(input[3]["role"], "user");
        }
        assert!(!request.to_string().contains("codex-mixin:compaction:v1:"));
    }
}

/// An older structured v1 token exercises compatibility independently of the
/// current compact endpoint, which only emits local text transcripts.
fn legacy_compaction_token() -> String {
    use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
    use ring::rand::SecureRandom;
    let secret = codex_mixin::config::ensure_compaction_secret().unwrap();
    let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(secret)
        .unwrap();
    let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &secret).unwrap());
    let mut payload = serde_json::to_vec(&json!({
        "version":1, "model":"older-custom-model", "created_at":1,
        "summary":{
            "goal":"legacy summary goal", "constraints":[], "decisions":[], "files":[],
            "tool_results":["private legacy tool results"], "pending_work":[]
        }
    }))
    .unwrap();
    let mut nonce = [0_u8; 12];
    ring::rand::SystemRandom::new().fill(&mut nonce).unwrap();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::empty(),
        &mut payload,
    )
    .unwrap();
    let mut token = nonce.to_vec();
    token.extend(payload);
    format!(
        "codex-mixin:compaction:v1:{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token)
    )
}

async fn assert_compaction_replay_completes(
    gateway_url: &str,
    mut body: Value,
    websocket: bool,
    session: Option<&str>,
) {
    let response = if websocket {
        body["type"] = json!("response.create");
        let mut request = format!(
            "{}/v1/responses",
            gateway_url.replacen("http://", "ws://", 1)
        )
        .into_client_request()
        .unwrap();
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
        if let Some(session) = session {
            request
                .headers_mut()
                .insert("x-session-id", session.parse().unwrap());
        }
        let (mut socket, _) = connect_async(request).await.unwrap();
        socket
            .send(WsMessage::Text(body.to_string().into()))
            .await
            .unwrap();
        websocket_response_frames(&mut socket).await.join("\n")
    } else {
        let mut request = reqwest::Client::new()
            .post(format!("{gateway_url}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&body);
        if let Some(session) = session {
            request = request.header("x-session-id", session);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{text}");
        text
    };
    assert!(
        response.contains("\"type\":\"response.completed\""),
        "{response}"
    );
    assert!(
        !response.contains("\"type\":\"response.failed\""),
        "{response}"
    );
}

#[tokio::test]
async fn continues_after_unreadable_local_compaction_on_http_and_websocket() {
    let (upstream_url, provider_requests) = spawn_mock_upstream(MockMode::Text).await;
    let (mut config, official_requests, _, _auth_home) = mock_official_gateway_config(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(30),
    )
    .await;
    config.providers[0].base_url = upstream_url;
    let gateway_url = spawn_gateway_with_config(config).await;
    // This has the local prefix but cannot authenticate with the current key,
    // as happens when a checkpoint outlives a key rotation.
    let unreadable = format!(
        "codex-mixin:compaction:v1:{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0_u8; 40])
    );
    for model in ["gpt-6.1-sol", "Claude Sonnet 5-custom"] {
        for websocket in [false, true] {
            assert_compaction_replay_completes(&gateway_url, json!({
                "model": model, "stream": true,
                "input": [
                    {"type":"compaction", "encrypted_content":unreadable},
                    {"type":"message", "role":"user", "content":[{"type":"input_text", "text":"visible follow-up"}]}
                ]
            }), websocket, None).await;
        }
    }
    for requests in [&official_requests, &provider_requests] {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            let replay = request.to_string();
            assert!(!replay.contains(&unreadable));
            assert!(replay.contains("could not be authenticated"));
            assert!(replay.contains("visible follow-up"));
        }
    }
}

#[tokio::test]
async fn handles_context_checkpoints_when_switching_providers() {
    let (upstream_url, provider_requests) = spawn_mock_upstream(MockMode::Text).await;
    let (mut config, official_requests, _, _auth_home) = mock_official_gateway_config(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(30),
    )
    .await;
    config.providers[0].base_url = upstream_url;
    config.context.enabled = true;
    config.context.context_window_tokens = Some(50_000);
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config.clone(), &database_path).await;
    let session = "cross-provider-checkpoint";
    let token = request_context_checkpoint(&gateway_url, session).await;
    assert!(token.starts_with("codex-mixin:context:v2:"));

    config.context.enabled = false;
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;
    for model in ["gpt-6.1-sol", "Claude Sonnet 5-custom"] {
        for websocket in [false, true] {
            // Without session identity the gateway cannot resolve the archive.
            // The token must become a notice, never an upstream token or a
            // silently discarded item in a custom converter.
            assert_compaction_replay_completes(&gateway_url, json!({
                "model":model, "stream":true,
                "input":[
                    {"type":"compaction", "encrypted_content":token},
                    {"type":"message", "role":"user", "content":[{"type":"input_text", "text":"visible follow-up"}]}
                ]
            }), websocket, None).await;
        }
    }
    for requests in [&official_requests, &provider_requests] {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            let replay = request.to_string();
            assert!(!replay.contains("codex-mixin:context:v2:"));
            assert!(replay.contains("archived session is unavailable"));
            assert!(replay.contains("visible follow-up"));
        }
    }

    for websocket in [false, true] {
        assert_compaction_replay_completes(&gateway_url, json!({
            "model":"gpt-6.1-sol", "stream":true,
            "input":[
                {"type":"compaction", "encrypted_content":token},
                {"type":"message", "role":"user", "content":[{"type":"input_text", "text":"resume archived context"}]}
            ]
        }), websocket, Some(session)).await;
    }
    let requests = official_requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for request in &requests[2..] {
        let replay = request.to_string();
        assert!(replay.contains("distinctive opening request"));
        assert!(replay.contains("resume archived context"));
        assert!(!replay.contains("codex-mixin:context:v2:"));
        assert!(!replay.contains("archived session is unavailable"));
    }
}

#[tokio::test]
async fn official_recompaction_keeps_archived_history_with_context_off() {
    let (mut config, official_requests, _, _auth_home) = mock_official_gateway_config(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(30),
    )
    .await;
    let (upstream_url, _) = spawn_mock_upstream(MockMode::Text).await;
    config.providers[0].base_url = upstream_url;
    config.context.enabled = true;
    config.context.context_window_tokens = Some(50_000);
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let gateway_url = spawn_gateway_with_context(config.clone(), &database_path).await;
    let session = "recompact-with-context-off";
    let token = request_context_checkpoint(&gateway_url, session).await;

    config.context.enabled = false;
    let gateway_url = spawn_gateway_with_context(config, &database_path).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .header("x-session-id", session)
        .json(&json!({"model": "gpt-6.1-sol", "input": [
            {"type": "compaction", "encrypted_content": token},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "after checkpoint"}]}
        ]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.bytes().await.unwrap();

    let requests = official_requests.lock().unwrap();
    let replay = requests.last().unwrap().to_string();
    assert!(replay.contains("distinctive opening request"), "{replay}");
    assert!(replay.contains("after checkpoint"));
    assert!(!replay.contains("codex-mixin:context:v2:"));
    assert!(!replay.contains("archived session is unavailable"));
}

#[tokio::test]
async fn compacts_openai_chat_provider_into_mixin_token() {
    let (upstream_url, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream_url);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway_url = spawn_gateway_with_config(config).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .json(&json!({"model": "gpt-5.6-sol-custom", "input": "continue"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["output"][0]["type"], "compaction");
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn compacts_baidu_gpt_through_responses_provider() {
    let (upstream_url, requests) = spawn_baidu_protocol_upstream().await;
    let mut config = test_config(upstream_url);
    configure_baidu_policy(&mut config);
    configure_custom_headers_from_env(&mut config);
    config.providers[0].model_source = ProviderModelSource::BaiduOneApi;
    configure_model_protocol(
        &mut config,
        "gpt-5.6-sol",
        ProviderProtocol::OpenAiResponses,
        "/v1/responses",
    );
    let gateway_url = spawn_gateway_with_config(config).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .json(&json!({"model": "gpt-5.6-sol-custom", "input": "continue"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["output"][0]["type"], "compaction");
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn forwards_official_compact_request_and_opaque_token() {
    let (official_url, requests, auth_headers, account_headers, _, forwarded_headers) =
        spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let codex_home = tempfile::tempdir().unwrap();
    let auth_path = codex_home.path().join("auth.json");
    std::fs::write(
        &auth_path,
        r#"{"tokens":{"access_token":"codex-oauth-token","account_id":"account-1"}}"#,
    )
    .unwrap();
    let mut config = test_config("http://127.0.0.1:1".to_owned());
    config.providers[0].cached_models.clear();
    config.providers[0].selected_models.clear();
    config.official_responses_url = format!("{official_url}/v1/responses");
    config.codex_auth_path = auth_path.clone();
    super::configure_default_official_fixture(&mut config, auth_path);
    let gateway_url = spawn_gateway_with_config(config).await;
    let request_body = json!({
        "model": "gpt-5.5",
        "input": "summarize",
        "stream": false,
        "previous_response_id": "resp_123",
        "unknown_future_field": {"preserve": true}
    });
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses/compact"))
        .bearer_auth("gateway-key")
        .header("x-request-id", "request-123")
        .header("thread-id", "compact-thread")
        .json(&request_body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["output"][0]["encrypted_content"],
        "official-opaque-token"
    );
    assert_eq!(requests.lock().unwrap().as_slice(), &[request_body]);
    assert_eq!(
        auth_headers.lock().unwrap().as_slice(),
        &[Some("Bearer codex-oauth-token".to_owned())]
    );
    assert_eq!(
        account_headers.lock().unwrap().as_slice(),
        &[Some("account-1".to_owned())]
    );
    let forwarded = forwarded_headers.lock().unwrap();
    assert_eq!(
        forwarded[0]["session-id"],
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, b"thread-id\0compact-thread").to_string()
    );
    assert_eq!(
        forwarded[0]
            .get("x-request-id")
            .and_then(|value| value.to_str().ok()),
        Some("request-123")
    );
}

#[tokio::test]
async fn chat_upstream_keeps_each_user_and_tool_image_detail() {
    let (upstream, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway = spawn_gateway_with_config(config).await;
    let image = png_data_url(9, 12);
    let screenshot = png_data_url(15, 10);
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model":"gpt-5.6-sol-custom","stream":true,
            "input":[
                {"type":"message","role":"user","content":[
                    {"type":"input_text","text":"Compare the previews."},
                    {"type":"input_image","image_url":image,"detail":"low"},
                    {"type":"input_image","image_url":image,"detail":"original"},
                    {"type":"input_image","image_url":image,"detail":"auto"},
                    {"type":"input_image","image_url":image}
                ]},
                {"type":"function_call","call_id":"shot","name":"capture","arguments":"{}"},
                {"type":"function_call_output","call_id":"shot","output":[
                    {"type":"input_image","image_url":screenshot,"detail":"high"}
                ]}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let messages = &sent[0]["messages"];
    let user = &messages[0]["content"];
    for (index, detail) in ["low", "original", "auto"].iter().enumerate() {
        assert_eq!(
            user[index + 1],
            json!({
                "type":"image_url","image_url":{"url":image,"detail":detail}
            })
        );
    }
    assert_eq!(user[4]["image_url"], json!({"url":image}));
    assert_eq!(messages[2]["tool_call_id"], "shot");
    assert!(messages[2]["content"].is_string());
    assert_eq!(messages[3]["role"], "user");
    assert_eq!(
        messages[3]["content"][1]["image_url"],
        json!({
            "url":screenshot,"detail":"high"
        })
    );
}

#[tokio::test]
async fn maps_openai_chat_stream_to_responses_sse() {
    let (upstream_url, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream_url);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let mut request = responses_request();
    request["reasoning"] = json!({"effort": "high"});
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("response.output_text.delta"));
    assert!(body.contains("hello openai"));
    assert!(body.contains("response.completed"));

    let upstream_request = requests.lock().unwrap()[0].clone();
    assert_eq!(upstream_request["model"], "DeepSeek-V4-Flash");
    assert_eq!(upstream_request["messages"][0]["role"], "system");
    assert_eq!(upstream_request["messages"][1]["role"], "system");
    assert_eq!(upstream_request["messages"][2]["role"], "user");
    assert_eq!(upstream_request["tools"].as_array().unwrap().len(), 1);
    assert_eq!(upstream_request["reasoning_effort"], "high");
}

#[tokio::test]
async fn maps_oneapi_affinity_for_openai_chat() {
    let (upstream_url, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream_url);
    configure_baidu_policy(&mut config);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway_url = spawn_gateway_with_config(config).await;
    let mut request = responses_request();
    request["service_tier"] = json!("priority");
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("thread-id", "openai-chat-thread")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();

    let upstream_request = requests.lock().unwrap()[0].clone();
    let hash_key = upstream_request["__x_hash_key"].as_str().unwrap();
    assert!(uuid::Uuid::parse_str(hash_key).is_ok());
    assert_eq!(upstream_request["service_tier"], "priority");
}

#[tokio::test]
async fn maps_tool_use_to_responses_function_call() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Tool).await;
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
    let body = response.text().await.unwrap();
    assert!(body.contains("\"type\":\"function_call\""));
    assert!(body.contains("\"name\":\"exec_command\""));
    assert!(body.contains("\\\"cmd\\\":\\\"pwd\\\""));
    assert!(!body.contains("{}{\\\"cmd\\\""));

    let upstream_request = requests.lock().unwrap()[0].clone();
    assert_eq!(upstream_request["tools"][0]["name"], "exec_command");
}

#[tokio::test]
async fn maps_baidu_fable_mcp_tool_name_back_to_codex() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::FableMcpTool).await;
    let mut config = test_config(upstream_url);
    configure_baidu_policy(&mut config);
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let mut request = responses_request();
    request["model"] = json!("Fable 5-custom");

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("session-id", "fable-tool-session")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("\"type\":\"function_call\""));
    assert!(body.contains("\"name\":\"exec_command\""));
    assert!(!body.contains("\"name\":\"mcp__codex__exec_command\""));

    let upstream_request = requests.lock().unwrap()[0].clone();
    assert_eq!(upstream_request["model"], "Fable 5");
    assert_eq!(
        upstream_request["tools"][0]["name"],
        "mcp__codex__exec_command"
    );
}

#[tokio::test]
async fn preserves_namespaced_tool_call_for_codex_executor() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::NamespacedTool).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let client = reqwest::Client::new();
    let mut request = responses_request();
    request["tools"] = json!([{
        "type": "namespace",
        "name": "collaboration",
        "tools": [{
            "type": "function",
            "name": "spawn_agent",
            "parameters": {"type": "object"}
        }]
    }]);

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("\"namespace\":\"collaboration\""));
    assert!(body.contains("\"name\":\"spawn_agent\""));
    assert!(!body.contains("\"name\":\"collaboration__spawn_agent\""));
    assert!(!body.contains("collaboration.spawn_agent"));
    assert_eq!(
        requests.lock().unwrap()[0]["tools"][0]["name"],
        "collaboration__spawn_agent"
    );
}

#[tokio::test]
async fn custom_image_tool_calls_configured_upstream_generation_endpoint() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ImageTool).await;
    let mut config = test_config(upstream_url);
    config.providers[0].preset_id = Some("baidu-oneapi".to_owned());
    let gateway_url = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&image_tool_request())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("\"type\":\"function_call\""), "{body}");
    assert!(body.contains("event: response.completed"));
    assert!(!body.contains("\"type\":\"image_generation_call\""));
    let arguments = image_tool_arguments(&body);
    let routed_prompt = arguments["prompt"].as_str().unwrap();
    assert!(routed_prompt.starts_with("draw a blue square"));
    assert!(routed_prompt.contains("codex-mixin-image-route:"));

    let image_response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "prompt": routed_prompt,
            "model": "gpt-image-2",
            "background": "auto",
            "quality": "auto",
            "size": "auto"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(image_response.status(), StatusCode::OK);
    let image: Value = image_response.json().await.unwrap();
    assert_eq!(image["data"][0]["b64_json"], "aW1hZ2UtYnl0ZXM=");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["tools"][0]["name"], "image_gen__imagegen");
    assert_eq!(requests[1]["model"], "gpt-image-2");
    assert_eq!(requests[1]["prompt"], "draw a blue square");
}

/// A request can produce its tool continuation *after* publication. It is
/// usable against the same owner but never forwarded to a reassigned endpoint.
#[tokio::test]
async fn late_image_continuation_keeps_only_its_unchanged_owner() {
    use codex_mixin::server::{ServeExit, serve_with_reloads};
    use tokio::sync::{Notify, mpsc, oneshot};
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let owner = MockState {
        mode: MockMode::ImageTool,
        requests: Default::default(),
    };
    let upstream = Router::new()
        .route(
            "/v1/messages",
            post({
                let (arrived, release) = (arrived.clone(), release.clone());
                move |state, headers, body| {
                    let (arrived, release) = (arrived.clone(), release.clone());
                    async move {
                        arrived.notify_one();
                        release.notified().await;
                        mock_messages(state, headers, body).await
                    }
                }
            }),
        )
        .route("/v1/images/generations", post(mock_image_generations))
        .with_state(owner);
    let mut config = test_config(spawn_router(upstream).await);
    config.providers[0].preset_id = Some("baidu-oneapi".into());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    config.bind = listener.local_addr().unwrap();
    let base = format!("http://{}", config.bind);
    let (changes, mut rx) = mpsc::channel::<(GatewayConfig, oneshot::Sender<()>)>(1);
    let initial = config.clone();
    let server = tokio::spawn(async move {
        serve_with_reloads(initial, listener, async move |live| {
            while let Some((revision, done)) = rx.recv().await {
                live.apply(revision).await.unwrap();
                done.send(()).unwrap();
            }
            ServeExit::Shutdown
        })
        .await
        .unwrap();
    });
    let publish = |revision| {
        let tx = changes.clone();
        async move {
            let (done, ack) = oneshot::channel();
            tx.send((revision, done)).await.unwrap();
            ack.await.unwrap();
        }
    };
    let client = reqwest::Client::new();
    let request = client
        .post(format!("{base}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&image_tool_request());
    let old = tokio::spawn(async move {
        request
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(10), arrived.notified())
        .await
        .unwrap();
    config.default_max_tokens += 1;
    publish(config.clone()).await;
    release.notify_one();
    let args = image_tool_arguments(&old.await.unwrap());
    let image = || {
        client
            .post(format!("{base}/v1/images/generations"))
            .bearer_auth("gateway-key")
            .json(&json!({"prompt":args["prompt"],"model":"gpt-image-2"}))
            .send()
    };
    assert_eq!(image().await.unwrap().status(), StatusCode::OK);
    let (replacement, records) = spawn_mock_upstream(MockMode::ImageTool).await;
    config.providers[0].base_url = replacement;
    publish(config).await;
    let expired = image().await.unwrap();
    assert_eq!(expired.status(), StatusCode::BAD_REQUEST);
    assert!(expired.text().await.unwrap().contains("unknown or expired"));
    assert!(records.lock().unwrap().is_empty());
    drop(changes);
    server.await.unwrap();
}

#[tokio::test]
async fn openai_chat_image_tool_calls_configured_upstream_generation_endpoint() {
    let (upstream_url, requests) = spawn_mock_openai_image_chat().await;
    let mut config = test_config(upstream_url);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway_url = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&image_tool_request())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("\"type\":\"function_call\""), "{body}");
    assert!(body.contains("event: response.completed"));
    assert!(!body.contains("\"type\":\"image_generation_call\""));
    let routed_prompt = image_tool_arguments(&body)["prompt"]
        .as_str()
        .unwrap()
        .to_owned();

    let image_response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .bearer_auth("gateway-key")
        .json(&json!({"prompt":routed_prompt,"model":"gpt-image-2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(image_response.status(), StatusCode::OK);

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]["tools"][0]["function"]["name"],
        "image_gen__imagegen"
    );
    assert_eq!(requests[1]["model"], "gpt-image-2");
}

#[tokio::test]
async fn auxiliary_provider_receives_unmarked_image_generation_requests() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ImageTool).await;
    let mut config = test_config(upstream_url);
    config.providers[0].auxiliary_model_upstream = true;
    config.providers[0].preset_id = Some("baidu-oneapi".to_owned());
    let gateway_url = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .bearer_auth("gateway-key")
        .json(&json!({"prompt":"draw a green square","model":"gpt-image-2"}))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["prompt"], "draw a green square");
    assert_eq!(requests[0]["model"], "gpt-image-2");
}

#[tokio::test]
async fn custom_image_tool_uses_official_backend_without_upstream_image_endpoint() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ImageTool).await;
    let (official_url, official_requests, auth_headers, account_headers, _, _) =
        spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let mut config = test_config(upstream_url);
    config.official_responses_url = format!("{official_url}/v1/responses");
    let codex_home = tempfile::tempdir().unwrap();
    let auth_path = codex_home.path().join("auth.json");
    std::fs::write(
        &auth_path,
        r#"{"tokens":{"access_token":"codex-oauth-token","account_id":"account-1"}}"#,
    )
    .unwrap();
    config.codex_auth_path = auth_path.clone();
    super::configure_default_official_fixture(&mut config, auth_path);
    let gateway_url = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&image_tool_request())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("\"type\":\"function_call\""), "{body}");
    assert!(body.contains("\"namespace\":\"image_gen\""));
    assert!(body.contains("\"name\":\"imagegen\""));
    assert!(!body.contains("\"type\":\"image_generation_call\""));
    let prompt = image_tool_arguments(&body)["prompt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!prompt.contains("codex-mixin-image-route:"));

    let image_request = json!({"prompt":prompt,"model":"gpt-image-2"});
    let image_response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .bearer_auth("gateway-key")
        .json(&image_request)
        .send()
        .await
        .unwrap();
    assert_eq!(image_response.status(), StatusCode::OK);
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(
        official_requests.lock().unwrap().as_slice(),
        &[image_request]
    );
    assert_eq!(
        auth_headers.lock().unwrap().as_slice(),
        &[Some("Bearer codex-oauth-token".to_owned())]
    );
    assert_eq!(
        account_headers.lock().unwrap().as_slice(),
        &[Some("account-1".to_owned())]
    );
}

#[tokio::test]
async fn custom_image_generation_endpoint_failure_is_explicit() {
    let (upstream_url, _) = spawn_mock_upstream(MockMode::ImageToolFailure).await;
    let mut config = test_config(upstream_url);
    config.providers[0].preset_id = Some("baidu-oneapi".to_owned());
    let gateway_url = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&image_tool_request())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    let routed_prompt = image_tool_arguments(&body)["prompt"]
        .as_str()
        .unwrap()
        .to_owned();

    let image_response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .bearer_auth("gateway-key")
        .json(&json!({"prompt":routed_prompt,"model":"gpt-image-2"}))
        .send()
        .await
        .unwrap();

    assert_eq!(image_response.status(), StatusCode::BAD_GATEWAY);
    let error: Value = image_response.json().await.unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("image model unavailable")
    );
}

#[tokio::test]
async fn rejects_unknown_custom_image_route_marker_without_official_fallback() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ImageTool).await;
    let mut config = test_config(upstream_url);
    config.providers[0].preset_id = Some("baidu-oneapi".to_owned());
    let gateway_url = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "prompt": "draw\n\n<!-- codex-mixin-image-route:00000000000000000000000000000000 -->",
            "model": "gpt-image-2"
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn maps_freeform_tool_back_to_custom_tool_call() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::CustomTool).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let client = reqwest::Client::new();
    let mut request = responses_request();
    request["tools"] = json!([{
        "type": "custom",
        "name": "apply_patch",
        "description": "Apply a patch",
        "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}
    }]);

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("\"type\":\"custom_tool_call\""));
    assert!(body.contains("\"name\":\"apply_patch\""));
    assert!(body.contains("*** Begin Patch"));
    assert_eq!(
        requests.lock().unwrap()[0]["tools"][0]["name"],
        "apply_patch"
    );
    assert_eq!(
        requests.lock().unwrap()[0]["tools"][0]["input_schema"]["required"],
        json!(["input"])
    );
}

#[tokio::test]
async fn websocket_switches_from_opaque_official_compaction_to_custom_model() {
    let (upstream_url, upstream_requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let websocket_url = gateway_url.replacen("http://", "ws://", 1);
    let mut request = format!("{websocket_url}/v1/responses")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();

    socket
        .send(WsMessage::Text(
            json!({
                "type": "response.create",
                "model": "Claude Sonnet 5-custom",
                "instructions": "Continue the task.",
                "input": [
                    {
                        "type": "compaction",
                        "id": "cmp_official",
                        "created_by": "openai",
                        "encrypted_content": "official-opaque-token"
                    },
                    {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "continue after switching models"}]
                    }
                ]
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let frames = websocket_response_frames(&mut socket).await.join("\n");
    assert!(
        frames.contains("\"type\":\"response.completed\""),
        "{frames}"
    );

    let requests = upstream_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let upstream = requests[0].to_string();
    assert!(
        !upstream.contains("official-opaque-token"),
        "the provider-foreign opaque checkpoint was replayed: {upstream}"
    );
    assert!(
        upstream.contains(
            "Compaction checkpoint from a different provider was omitted because its opaque state cannot be transferred"
        ),
        "the switch must make the context degradation explicit: {upstream}"
    );
    assert!(upstream.contains("continue after switching models"));
}

#[tokio::test]
async fn maps_deferred_tool_search_back_to_codex_call() {
    let (upstream_url, _) = spawn_mock_upstream(MockMode::ToolSearch).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let client = reqwest::Client::new();
    let mut request = responses_request();
    request["tools"] = json!([{
        "type": "tool_search",
        "execution": "client",
        "description": "Search deferred tools",
        "parameters": {
            "type": "object",
            "properties": {"query": {"type": "string"}}
        }
    }]);

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("\"type\":\"tool_search_call\""));
    assert!(body.contains("\"execution\":\"client\""));
    assert!(body.contains("\"query\":\"calendar create\""));
}

async fn run_baidu_web_search_fixture_sse(events: Vec<Value>) -> String {
    let mut all = vec![json!({
        "type": "message_start",
        "message": {"id": "chatcmpl-fixture", "type": "message", "role": "assistant", "content": [], "model": "kimi-k3.2-flash", "stop_reason": null, "usage": {"input_tokens": 29, "output_tokens": 0}}
    })];
    all.extend(events);
    let sse: String = all
        .into_iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect();
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post(move || {
            let sse = sse.clone();
            async move {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(sse))
                    .unwrap()
            }
        }),
    ))
    .await;
    let mut config = test_config(upstream);
    config.providers[0].id = "baidu-oneapi".to_owned();
    config.enable_web_search_tool = true;
    let gateway_url = spawn_gateway_with_config(config).await;
    let mut request = responses_request();
    request["model"] = json!("DeepSeek-V4-Flash-baidu-oneapi");
    request["tools"] = json!([
        {"type":"function","name":"read","description":"read a file","parameters":{"type":"object","properties":{"path":{"type":"string"}}}},
        {"type":"web_search"}
    ]);
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.text().await.unwrap()
}

// Shape captured from Baidu OneAPI (Kimi K3.2 Flash, Anthropic Messages SSE): the model
// aborts an empty web search (no id, empty partial_json, tool_use_id-less empty result)
// and immediately continues to thinking plus client read tool calls.
#[tokio::test]
async fn skips_idless_empty_anthropic_web_search_and_continues_turn() {
    let body = run_baidu_web_search_fixture_sse(vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Search results for query: "}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use","name":"web_search"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":""}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"web_search_tool_result","content":[]}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"content_block_start","index":3,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":3,"delta":{"type":"thinking_delta","thinking":"Read the skill file first."}}),
        json!({"type":"content_block_stop","index":3}),
        json!({"type":"content_block_start","index":4,"content_block":{"type":"tool_use","id":"read_0_deadbeef","name":"read","input":{}}}),
        json!({"type":"content_block_delta","index":4,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"SKILL.md\"}"}}),
        json!({"type":"content_block_stop","index":4}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":40}}),
        json!({"type":"message_stop"}),
    ])
    .await;

    assert!(!body.contains("\"type\":\"response.failed\""), "{body}");
    assert!(!body.contains("missing id"), "{body}");
    assert!(!body.contains("\"type\":\"web_search_call\""), "{body}");
    assert!(body.contains("\"type\":\"reasoning\""), "{body}");
    assert!(body.contains("\"type\":\"function_call\""), "{body}");
    assert!(body.contains("\"name\":\"read\""), "{body}");
    assert!(body.contains("SKILL.md"), "{body}");
    assert!(body.contains("\"type\":\"response.completed\""), "{body}");
}

#[tokio::test]
async fn completes_idless_nonempty_anthropic_web_search() {
    let body = run_baidu_web_search_fixture_sse(vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","name":"web_search"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"rust lang\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","content":[{"type":"web_search_result","title":"Rust","url":"https://www.rust-lang.org/"}]}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":12}}),
        json!({"type":"message_stop"}),
    ])
    .await;

    assert!(!body.contains("\"type\":\"response.failed\""), "{body}");
    assert!(body.contains("\"type\":\"web_search_call\""), "{body}");
    assert!(body.contains("\"query\":\"rust lang\""), "{body}");
    assert!(body.contains("\"type\":\"response.completed\""), "{body}");
}

#[tokio::test]
async fn client_tool_use_missing_id_still_fails() {
    let body = run_baidu_web_search_fixture_sse(vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"read","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"SKILL.md\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}),
        json!({"type":"message_stop"}),
    ])
    .await;

    assert!(body.contains("\"type\":\"response.failed\""), "{body}");
    assert!(body.contains("tool call at index 0 missing id"), "{body}");
    assert!(!body.contains("\"type\":\"response.completed\""), "{body}");
}

fn parse_ws_fixture_events(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
        .collect()
}

fn web_search_lifecycle(body: &str) -> Vec<(String, String, String)> {
    parse_ws_fixture_events(body)
        .into_iter()
        .filter(|ev| {
            ev.get("item")
                .and_then(|it| it.get("type"))
                .and_then(Value::as_str)
                == Some("web_search_call")
        })
        .map(|ev| {
            let item = &ev["item"];
            (
                ev["type"].as_str().unwrap_or_default().to_owned(),
                item["id"].as_str().unwrap_or_default().to_owned(),
                format!(
                    "{}|{}",
                    item["status"].as_str().unwrap_or_default(),
                    item.pointer("/action/query")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ),
            )
        })
        .collect()
}

fn web_search_tool_block(index: u64, id: Option<&str>, query_fragment: &str) -> Vec<Value> {
    let mut cb = json!({"type": "server_tool_use", "name": "web_search"});
    if let Some(id) = id {
        cb["id"] = json!(id);
    }
    vec![
        json!({"type":"content_block_start","index":index,"content_block":cb}),
        json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":query_fragment}}),
        json!({"type":"content_block_stop","index":index}),
    ]
}

fn web_search_result_block(index: u64, tool_use_id: Option<&str>, content: Value) -> Vec<Value> {
    let mut cb = json!({"type": "web_search_tool_result", "content": content});
    if let Some(id) = tool_use_id {
        cb["tool_use_id"] = json!(id);
    }
    vec![
        json!({"type":"content_block_start","index":index,"content_block":cb}),
        json!({"type":"content_block_stop","index":index}),
    ]
}

fn end_turn_events() -> Vec<Value> {
    vec![
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":10}}),
        json!({"type":"message_stop"}),
    ]
}

fn non_empty_search_content(title: &str) -> Value {
    json!([{"type":"web_search_result","title":title,"url":"https://example.com"}])
}

fn assert_completed_response(body: &str) -> Vec<Value> {
    assert!(!body.contains("\"type\":\"response.failed\""), "{body}");
    let events = parse_ws_fixture_events(body);
    events
        .into_iter()
        .find(|ev| ev["type"] == "response.completed")
        .unwrap_or_else(|| panic!("missing response.completed: {body}"))["response"]["output"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

// Reviewer P1, sequence 1: real search A is pending and id-less empty search B is ignored,
// then B's id-less empty result arrives first. A must stay pending until A's own id'd result.
#[tokio::test]
async fn idless_empty_result_first_does_not_complete_real_pending_search() {
    for b_first in [true, false] {
        let mut events = Vec::new();
        events.extend(web_search_tool_block(
            0,
            Some("srv_real_a"),
            "{\"query\":\"alpha query\"}",
        ));
        events.extend(web_search_tool_block(1, None, ""));
        if b_first {
            events.extend(web_search_result_block(2, None, json!([])));
            events.extend(web_search_result_block(
                3,
                Some("srv_real_a"),
                non_empty_search_content("A"),
            ));
        } else {
            events.extend(web_search_result_block(
                2,
                Some("srv_real_a"),
                non_empty_search_content("A"),
            ));
            events.extend(web_search_result_block(3, None, json!([])));
        }
        events.extend(end_turn_events());
        let body = run_baidu_web_search_fixture_sse(events).await;
        let output = assert_completed_response(&body);
        let expected_lifecycle = vec![
            (
                "response.output_item.added".to_owned(),
                "srv_real_a".to_owned(),
                "in_progress|".to_owned(),
            ),
            (
                "response.output_item.done".to_owned(),
                "srv_real_a".to_owned(),
                "completed|alpha query".to_owned(),
            ),
        ];
        assert_eq!(
            web_search_lifecycle(&body),
            expected_lifecycle,
            "b_first={b_first}: {body}"
        );
        let ws_output: Vec<&Value> = output
            .iter()
            .filter(|it| it["type"] == "web_search_call")
            .collect();
        assert_eq!(ws_output.len(), 1, "b_first={b_first}: {body}");
        assert_eq!(ws_output[0]["id"], "srv_real_a");
        assert_eq!(ws_output[0]["status"], "completed");
        assert_eq!(ws_output[0]["action"]["query"], "alpha query");
    }
}

// Reviewer P1, multiple pending: A1 and A2 stay distinct regardless of where B's empty result lands.
#[tokio::test]
async fn multiple_pending_keep_ids_and_order_with_idless_empty_result_between_them() {
    let mut events = Vec::new();
    events.extend(web_search_tool_block(
        0,
        Some("srv_p1"),
        "{\"query\":\"q1\"}",
    ));
    events.extend(web_search_tool_block(
        1,
        Some("srv_p2"),
        "{\"query\":\"q2\"}",
    ));
    events.extend(web_search_tool_block(2, None, ""));
    // Return A2 first, then B's id-less empty result, then A1 last.
    events.extend(web_search_result_block(
        3,
        Some("srv_p2"),
        non_empty_search_content("A2"),
    ));
    events.extend(web_search_result_block(4, None, json!([])));
    events.extend(web_search_result_block(
        5,
        Some("srv_p1"),
        non_empty_search_content("A1"),
    ));
    events.extend(end_turn_events());

    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    let output_ws_ids: Vec<&str> = output
        .iter()
        .filter(|it| it["type"] == "web_search_call")
        .map(|it| it["id"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        output_ws_ids,
        vec!["srv_p1", "srv_p2"],
        "final output order must match added order: {body}"
    );
    let expected = vec![
        (
            "response.output_item.added".to_owned(),
            "srv_p1".to_owned(),
            "in_progress|".to_owned(),
        ),
        (
            "response.output_item.added".to_owned(),
            "srv_p2".to_owned(),
            "in_progress|".to_owned(),
        ),
        (
            "response.output_item.done".to_owned(),
            "srv_p2".to_owned(),
            "completed|q2".to_owned(),
        ),
        (
            "response.output_item.done".to_owned(),
            "srv_p1".to_owned(),
            "completed|q1".to_owned(),
        ),
    ];
    assert_eq!(web_search_lifecycle(&body), expected, "{body}");
}

// Reviewer P1, ambiguous / non-empty evidence: must fail explicitly instead of dropping content
// or completing an arbitrary pending search with the wrong payload.
#[tokio::test]
async fn ambiguous_or_nonempty_idless_results_fail_explicitly_without_false_done() {
    let mut cases = Vec::new();
    // Case 1: one ignored id-less empty search + one real pending search + id-less NON-EMPTY result.
    {
        let mut ev = web_search_tool_block(0, None, "");
        ev.extend(web_search_tool_block(
            1,
            Some("srv_keep"),
            "{\"query\":\"keep\"}",
        ));
        ev.extend(web_search_result_block(
            2,
            None,
            non_empty_search_content("not empty"),
        ));
        ev.extend(end_turn_events());
        cases.push(("ignored-plus-nonempty", ev, vec!["srv_keep"]));
    }
    // Case 2: one ignored id-less empty search + id-less search ERROR result.
    {
        let mut ev = web_search_tool_block(0, None, "");
        ev.extend(web_search_tool_block(
            1,
            Some("srv_keep"),
            "{\"query\":\"keep\"}",
        ));
        ev.extend(web_search_result_block(
            2,
            None,
            json!([{"type":"web_search_tool_result_error","error":{"type":"too_many_requests","message":"rate limited"}}]),
        ));
        ev.extend(end_turn_events());
        cases.push(("ignored-plus-error", ev, vec!["srv_keep"]));
    }
    // Case 3: two pending real searches (no ignored id-less search) + id-less result (ambiguous owner).
    {
        let mut ev = web_search_tool_block(0, Some("srv_a"), "{\"query\":\"qa\"}");
        ev.extend(web_search_tool_block(
            1,
            Some("srv_b"),
            "{\"query\":\"qb\"}",
        ));
        ev.extend(web_search_result_block(
            2,
            None,
            non_empty_search_content("ambiguous"),
        ));
        ev.extend(end_turn_events());
        cases.push(("two-pending-ambiguous", ev, vec!["srv_a", "srv_b"]));
    }

    for (name, events, tracked_ids) in cases {
        let body = run_baidu_web_search_fixture_sse(events).await;
        assert!(
            body.contains("\"type\":\"response.failed\""),
            "{name} must fail explicitly: {body}"
        );
        assert!(
            !body.contains("\"type\":\"response.completed\""),
            "{name}: {body}"
        );
        let done_ids: Vec<String> = web_search_lifecycle(&body)
            .into_iter()
            .filter(|(ev, _, _)| ev == "response.output_item.done")
            .map(|(_, id, _)| id)
            .collect();
        for tid in &tracked_ids {
            assert!(
                !done_ids.iter().any(|d| d == tid),
                "{name} must not falsely complete {tid}: {body}"
            );
        }
    }
}

// Reviewer P2: placeholder ids must never collide with real upstream ids (even strings shaped like
// the old placeholder) and must not be reused across responses; real upstream ids stay verbatim.
#[tokio::test]
async fn idless_call_ids_are_unique_and_upstream_ids_kept_verbatim() {
    // Case a: real upstream id equals old placeholder format `srvtoolu_missing_1` while index 1 lacks id.
    {
        let mut events =
            web_search_tool_block(0, Some("srvtoolu_missing_1"), "{\"query\":\"real query\"}");
        events.extend(web_search_tool_block(
            1,
            None,
            "{\"query\":\"other query\"}",
        ));
        events.extend(web_search_result_block(
            2,
            Some("srvtoolu_missing_1"),
            non_empty_search_content("real"),
        ));
        events.extend(web_search_result_block(
            3,
            None,
            non_empty_search_content("other"),
        ));
        events.extend(end_turn_events());
        let body = run_baidu_web_search_fixture_sse(events).await;
        assert_completed_response(&body);
        let lifecycle = web_search_lifecycle(&body);
        let done_ids: Vec<&str> = lifecycle
            .iter()
            .filter(|(ev, _, _)| ev == "response.output_item.done")
            .map(|(_, id, _)| id.as_str())
            .collect();
        assert_eq!(done_ids.len(), 2, "{body}");
        assert!(
            done_ids.contains(&"srvtoolu_missing_1"),
            "upstream id must be preserved: {body}"
        );
        assert_ne!(
            done_ids[0], done_ids[1],
            "call ids must be distinct: {body}"
        );
    }

    // Case b: same block index=0 in two separate responses must not reuse the same call id.
    let mut ids = Vec::new();
    for _ in 0..2 {
        let mut events = web_search_tool_block(0, None, "{\"query\":\"repeat query\"}");
        events.extend(web_search_result_block(
            1,
            None,
            non_empty_search_content("repeat"),
        ));
        events.extend(end_turn_events());
        let body = run_baidu_web_search_fixture_sse(events).await;
        assert_completed_response(&body);
        let lifecycle = web_search_lifecycle(&body);
        let done_ids: Vec<String> = lifecycle
            .into_iter()
            .filter(|(ev, _, _)| ev == "response.output_item.done")
            .map(|(_, id, _)| id)
            .collect();
        assert_eq!(done_ids.len(), 1, "{body}");
        ids.push(done_ids[0].clone());
    }
    assert_ne!(
        ids[0], ids[1],
        "call ids must not be reused across responses: {ids:?}"
    );

    // Case c: non-empty upstream id with surrounding spaces is preserved verbatim (not trimmed).
    {
        let mut events =
            web_search_tool_block(0, Some(" srv_keep_spaces "), "{\"query\":\"keep\"}");
        events.extend(web_search_result_block(
            1,
            Some(" srv_keep_spaces "),
            non_empty_search_content("keep"),
        ));
        events.extend(end_turn_events());
        let body = run_baidu_web_search_fixture_sse(events).await;
        assert_completed_response(&body);
        let lifecycle = web_search_lifecycle(&body);
        assert!(
            lifecycle.iter().all(|(_, id, _)| id == " srv_keep_spaces "),
            "upstream id must stay verbatim: {body}"
        );
    }
}

fn caption_text_block(index: u64, chunks: &[&str]) -> Vec<Value> {
    let mut events = vec![json!({
        "type":"content_block_start","index":index,"content_block":{"type":"text","text":""}
    })];
    for chunk in chunks {
        events.push(json!({
            "type":"content_block_delta","index":index,
            "delta":{"type":"text_delta","text":chunk}
        }));
    }
    events.push(json!({"type":"content_block_stop","index":index}));
    events
}

fn thinking_block(index: u64, text: &str) -> Vec<Value> {
    vec![
        json!({"type":"content_block_start","index":index,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":index,"delta":{"type":"thinking_delta","thinking":text}}),
        json!({"type":"content_block_stop","index":index}),
    ]
}

fn function_tool_block(index: u64, id: &str, name: &str, input_json: &str) -> Vec<Value> {
    vec![
        json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}),
        json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":input_json}}),
        json!({"type":"content_block_stop","index":index}),
    ]
}

fn tool_use_stop_events() -> Vec<Value> {
    vec![
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":20}}),
        json!({"type":"message_stop"}),
    ]
}

fn assert_output_done_indices_aligned(body: &str, output: &[Value]) {
    let done_items: Vec<(usize, String)> = parse_ws_fixture_events(body)
        .into_iter()
        .filter(|ev| ev["type"] == "response.output_item.done")
        .map(|ev| {
            (
                ev["output_index"].as_u64().unwrap() as usize,
                ev["item"]["id"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let expected: Vec<(usize, String)> = output
        .iter()
        .enumerate()
        .map(|(idx, item)| (idx, item["id"].as_str().unwrap_or_default().to_owned()))
        .collect();
    // web_search_call emits added at start and done on completion; compare the final done per item order
    let mut last_done: Vec<(usize, String)> = Vec::new();
    for (idx, id) in done_items {
        if let Some(pos) = last_done.iter().position(|(_, existing)| existing == &id) {
            last_done.remove(pos);
        }
        last_done.push((idx, id));
    }
    assert_eq!(
        last_done, expected,
        "done indices must match completed output: {body}"
    );
}

#[tokio::test]
async fn skips_idless_empty_web_search_drops_banner_caption() {
    let mut events = caption_text_block(0, &["Search results for query: "]);
    events.extend(web_search_tool_block(1, None, ""));
    events.extend(web_search_result_block(2, None, json!([])));
    events.extend(thinking_block(3, "Read the file directly."));
    events.extend(function_tool_block(
        4,
        "read_0_caption",
        "read",
        "{\"path\":\"SKILL.md\"}",
    ));
    events.extend(tool_use_stop_events());
    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    assert!(
        !body.contains("Search results for query:"),
        "orphan caption of skipped empty search leaked: {body}"
    );
    assert_eq!(
        output
            .iter()
            .map(|it| it["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["reasoning", "function_call"],
        "{body}"
    );
    assert_output_done_indices_aligned(&body, &output);
}

#[tokio::test]
async fn skips_empty_query_web_search_with_id_drops_banner_caption() {
    let mut events = caption_text_block(0, &["Search results for ", "query: "]);
    events.extend(web_search_tool_block(
        1,
        Some("srvtoolu_empty"),
        "{\"query\":\"\"}",
    ));
    events.extend(web_search_result_block(
        2,
        Some("srvtoolu_empty"),
        json!([]),
    ));
    events.extend(caption_text_block(3, &["Checked files locally."]));
    events.extend(end_turn_events());
    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    assert!(
        !body.contains("Search results for query:"),
        "caption of skipped id-having empty search leaked: {body}"
    );
    assert_eq!(output.len(), 1, "{output:?}");
    assert_eq!(output[0]["type"], "message", "{output:?}");
    assert_eq!(output[0]["phase"], "final_answer", "{output:?}");
    assert_eq!(
        output[0]["content"][0]["text"], "Checked files locally.",
        "{output:?}"
    );
    assert_output_done_indices_aligned(&body, &output);
}

#[tokio::test]
async fn consecutive_skipped_empty_web_searches_drop_all_captions() {
    let mut events = Vec::new();
    for base in [0, 3] {
        events.extend(caption_text_block(base, &["Search results for query: "]));
        events.extend(web_search_tool_block(base + 1, None, ""));
        events.extend(web_search_result_block(base + 2, None, json!([])));
    }
    events.extend(thinking_block(6, "Continue locally."));
    events.extend(function_tool_block(
        7,
        "grep_1_caption",
        "read",
        "{\"path\":\"README.md\"}",
    ));
    events.extend(tool_use_stop_events());
    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    assert!(
        !body.contains("Search results for query:"),
        "consecutive skipped captions leaked: {body}"
    );
    assert_eq!(
        output
            .iter()
            .map(|it| it["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["reasoning", "function_call"],
        "{body}"
    );
    assert_output_done_indices_aligned(&body, &output);
}

#[tokio::test]
async fn completed_web_search_keeps_caption_before_web_search_call() {
    let mut events = caption_text_block(0, &["Search results for query: rust lang"]);
    events.extend(web_search_tool_block(
        1,
        Some("srv_real_keep"),
        "{\"query\":\"rust lang\"}",
    ));
    events.extend(web_search_result_block(
        2,
        Some("srv_real_keep"),
        non_empty_search_content("Rust"),
    ));
    events.extend(caption_text_block(3, &["Rust summary."]));
    events.extend(end_turn_events());
    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    assert_eq!(
        output
            .iter()
            .map(|it| it["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["message", "web_search_call", "message"],
        "{body}"
    );
    assert_eq!(
        output[0]["content"][0]["text"], "Search results for query: rust lang",
        "{output:?}"
    );
    assert_eq!(output[0]["phase"], "commentary", "{output:?}");
    assert_eq!(output[1]["action"]["query"], "rust lang", "{output:?}");
    assert_eq!(output[1]["status"], "completed", "{output:?}");
    assert_eq!(
        output[2]["content"][0]["text"], "Rust summary.",
        "{output:?}"
    );
    assert_eq!(output[2]["phase"], "final_answer", "{output:?}");
    assert_output_done_indices_aligned(&body, &output);
}

#[tokio::test]
async fn banner_like_text_not_attached_to_skipped_search_is_preserved() {
    // Case A: a non-skipped exact bare banner prefix followed by a normal tool call
    // must NOT be dropped (could be real model text).
    let mut events = caption_text_block(0, &["Search results for query: "]);
    events.extend(function_tool_block(
        1,
        "read_banner_a",
        "read",
        "{\"path\":\"a.txt\"}",
    ));
    events.extend(tool_use_stop_events());
    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    assert_eq!(output[0]["type"], "message", "{output:?}");
    assert_eq!(
        output[0]["content"][0]["text"], "Search results for query: ",
        "{output:?}"
    );

    // Case B: text that diverges from the banner prefix mid-way streams incrementally.
    let mut events = caption_text_block(
        0,
        &["Search results for queries", " in general documentation."],
    );
    events.extend(end_turn_events());
    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    let deltas: Vec<String> = parse_ws_fixture_events(&body)
        .into_iter()
        .filter(|ev| ev["type"] == "response.output_text.delta")
        .map(|ev| ev["delta"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        deltas.len() >= 2,
        "diverging non-caption text should stream incrementally: {deltas:?}"
    );
    assert_eq!(
        output[0]["content"][0]["text"], "Search results for queries in general documentation.",
        "{output:?}"
    );

    // Case C: a held bare banner followed by thinking (not directly a web_search)
    // is preserved as commentary before reasoning and never dropped.
    let mut events = caption_text_block(0, &["Search results for query: "]);
    events.extend(thinking_block(1, "Plan without search."));
    events.extend(caption_text_block(2, &["Final local answer."]));
    events.extend(end_turn_events());
    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    assert_eq!(
        output
            .iter()
            .map(|it| it["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["message", "reasoning", "message"],
        "{body}"
    );
    assert_eq!(
        output[0]["content"][0]["text"], "Search results for query: ",
        "{output:?}"
    );
    assert_eq!(output[0]["phase"], "commentary", "{output:?}");
    assert_eq!(
        output[2]["content"][0]["text"], "Final local answer.",
        "{output:?}"
    );
    assert_eq!(output[2]["phase"], "final_answer", "{output:?}");
    assert_output_done_indices_aligned(&body, &output);
}

#[tokio::test]
async fn adjacent_plain_text_blocks_stay_one_final_answer() {
    let mut events = caption_text_block(0, &["First sentence. "]);
    events.extend(caption_text_block(1, &["Second sentence."]));
    events.extend(end_turn_events());
    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    let messages: Vec<&Value> = output.iter().filter(|it| it["type"] == "message").collect();
    assert_eq!(
        messages.len(),
        1,
        "adjacent plain text must stay one message: {body}"
    );
    assert_eq!(
        messages[0]["content"][0]["text"], "First sentence. Second sentence.",
        "final answer must contain both sentences: {body}"
    );
    assert_eq!(messages[0]["phase"], "final_answer", "{body}");
}

#[tokio::test]
async fn caption_prefix_body_streams_on_first_non_whitespace_suffix() {
    let mut events =
        caption_text_block(0, &["Search results for query: ", "apples", " and oranges"]);
    events.extend(end_turn_events());
    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    let deltas: Vec<String> = parse_ws_fixture_events(&body)
        .into_iter()
        .filter(|ev| ev["type"] == "response.output_text.delta")
        .map(|ev| ev["delta"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        deltas,
        vec!["Search results for query: apples", " and oranges"],
        "first non-whitespace suffix must release buffered text immediately: {deltas:?}"
    );
    assert_eq!(
        output[0]["content"][0]["text"], "Search results for query: apples and oranges",
        "{output:?}"
    );
    assert_eq!(output[0]["phase"], "final_answer", "{output:?}");
}

#[tokio::test]
async fn unconfirmed_caption_text_is_preserved_on_upstream_error_or_eof() {
    // Case A: non-bare caption text followed by an upstream error event before block close.
    let mut events = vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Search results for query: apples"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" partial"}}),
        json!({"type":"error","error":{"type":"api_error","message":"upstream boom"}}),
    ];
    let body = run_baidu_web_search_fixture_sse(std::mem::take(&mut events)).await;
    assert!(body.contains("\"type\":\"response.failed\""), "{body}");
    assert!(
        body.contains("\"delta\":\"Search results for query: apples\""),
        "received body text lost before failure: {body}"
    );
    assert!(
        body.contains(" partial"),
        "later body chunk lost before failure: {body}"
    );

    // Case B: a still-held bare banner (only trailing whitespace) then premature EOF.
    let mut bare = caption_text_block(0, &["Search results for query: "]);
    // Drop the final content_block_stop so stream cuts off right after text_delta.
    bare.pop();
    // Do NOT send message_delta/message_stop: premature EOF triggers failure path.
    let body = run_baidu_web_search_fixture_sse(bare).await;
    assert!(body.contains("\"type\":\"response.failed\""), "{body}");
    assert!(
        body.contains("Search results for query: "),
        "received bare banner text lost on premature EOF: {body}"
    );
}

fn redacted_thinking_block(index: u64, data: &str) -> Vec<Value> {
    vec![
        json!({"type":"content_block_start","index":index,"content_block":{"type":"redacted_thinking","data":data}}),
        json!({"type":"content_block_stop","index":index}),
    ]
}

#[tokio::test]
async fn plain_text_around_thinking_keeps_order_and_unique_indices() {
    for use_redacted in [false, true] {
        let mut events = caption_text_block(0, &["text one"]);
        if use_redacted {
            events.extend(redacted_thinking_block(1, "redacted-payload"));
        } else {
            events.extend(thinking_block(1, "thinking step"));
        }
        events.extend(caption_text_block(2, &["text two"]));
        events.extend(end_turn_events());
        let body = run_baidu_web_search_fixture_sse(events).await;
        let output = assert_completed_response(&body);
        assert_eq!(
            output
                .iter()
                .map(|it| it["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["message", "reasoning", "message"],
            "redacted={use_redacted}: {body}"
        );
        assert_eq!(output[0]["content"][0]["text"], "text one", "{output:?}");
        assert_eq!(output[0]["phase"], "commentary", "{output:?}");
        assert_eq!(output[2]["content"][0]["text"], "text two", "{output:?}");
        assert_eq!(output[2]["phase"], "final_answer", "{output:?}");

        let events_parsed = parse_ws_fixture_events(&body);
        for kind in ["response.output_item.added", "response.output_item.done"] {
            let emitted: Vec<(u64, String)> = events_parsed
                .iter()
                .filter(|ev| ev["type"] == kind)
                .map(|ev| {
                    (
                        ev["output_index"].as_u64().unwrap(),
                        ev["item"]["id"].as_str().unwrap().to_owned(),
                    )
                })
                .collect();
            let expected: Vec<(u64, String)> = output
                .iter()
                .enumerate()
                .map(|(idx, it)| (idx as u64, it["id"].as_str().unwrap().to_owned()))
                .collect();
            assert_eq!(
                emitted, expected,
                "{kind} indices mismatch (redacted={use_redacted}): {body}"
            );
        }
    }
}

#[tokio::test]
async fn caption_in_second_adjacent_text_block_drops_only_its_own_block() {
    // Reviewer case A: adjacent ordinary text then caption block then skipped search.
    // Only the caption block's own text may be dropped; the preceding sentence survives.
    let mut events = caption_text_block(0, &["I will look it up. "]);
    events.extend(caption_text_block(1, &["Search results for query: "]));
    events.extend(web_search_tool_block(2, None, ""));
    events.extend(web_search_result_block(3, None, json!([])));
    events.extend(caption_text_block(4, &["answer"]));
    events.extend(end_turn_events());
    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    let texts: Vec<&str> = output
        .iter()
        .filter(|it| it["type"] == "message")
        .map(|it| it["content"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, vec!["I will look it up. ", "answer"], "{body}");
    assert!(!body.contains("Search results for query:"), "{body}");
    assert_output_done_indices_aligned(&body, &output);
}

#[tokio::test]
async fn caption_separated_by_thinking_from_skipped_search_is_kept() {
    // Reviewer case B: caption text -> thinking -> skipped empty search -> answer.
    // The banner is NOT directly adjacent to the search, so it must not be dropped.
    let mut events = caption_text_block(0, &["Search results for query: "]);
    events.extend(thinking_block(1, "Think before attempting any search."));
    events.extend(web_search_tool_block(2, None, ""));
    events.extend(web_search_result_block(3, None, json!([])));
    events.extend(caption_text_block(4, &["answer"]));
    events.extend(end_turn_events());
    let body = run_baidu_web_search_fixture_sse(events).await;
    let output = assert_completed_response(&body);
    let texts: Vec<&str> = output
        .iter()
        .filter(|it| it["type"] == "message")
        .map(|it| it["content"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        vec!["Search results for query: ", "answer"],
        "{body}"
    );
    assert!(
        output.iter().all(|it| it["type"] != "web_search_call"),
        "{body}"
    );
    assert_output_done_indices_aligned(&body, &output);
}

#[tokio::test]
async fn same_block_text_survives_empty_search_regardless_of_sse_chunking() {
    let cases: Vec<(&str, Vec<&str>)> = vec![
        ("Press Search", vec!["Press Search"]),
        ("Press Search", vec!["Press ", "Search"]),
        ("Press Search", vec!["Press", " Search"]),
        (
            "Print this label: Search results for query: ",
            vec!["Print this label: ", "Search results for query: "],
        ),
        ("Search", vec!["Search"]),
        ("Search", vec!["S", "earch"]),
    ];
    for with_id in [false, true] {
        for (expected, chunks) in &cases {
            let mut events = caption_text_block(0, chunks);
            if with_id {
                events.extend(web_search_tool_block(1, Some("srvtoolu_chunk_t"), ""));
                events.extend(web_search_result_block(
                    2,
                    Some("srvtoolu_chunk_t"),
                    json!([]),
                ));
            } else {
                events.extend(web_search_tool_block(1, None, ""));
                events.extend(web_search_result_block(2, None, json!([])));
            }
            events.extend(caption_text_block(3, &["Final answer."]));
            events.extend(end_turn_events());
            let body = run_baidu_web_search_fixture_sse(events).await;
            let output = assert_completed_response(&body);
            let texts: Vec<&str> = output
                .iter()
                .filter(|it| it["type"] == "message")
                .map(|it| it["content"][0]["text"].as_str().unwrap())
                .collect();
            assert_eq!(
                texts,
                vec![*expected, "Final answer."],
                "chunking/id dependence (chunks={chunks:?}, with_id={with_id}): {body}"
            );
            assert!(
                output.iter().all(|it| it["type"] != "web_search_call"),
                "{body}"
            );
        }
    }
}
