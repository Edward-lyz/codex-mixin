use super::*;

#[tokio::test]
async fn claude_desktop_converts_openai_chat_stream_and_response() {
    use codex_mixin::clients::claude_desktop::route_id;
    let (upstream_url, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream_url);
    configure_openai_chat(&mut config, "/chat/completions");
    config.gateway_client_keys.claude_desktop = Some("desktop-key".to_owned());
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    for stream in [true, false] {
        let response = client
            .post(format!("{gateway_url}/claude-desktop/v1/messages"))
            .bearer_auth("desktop-key")
            .json(&json!({
                "model": format!("{}[1m]", route_id("gpt-5.6-sol-custom")),
                "max_tokens":1024, "stream":stream,
                "messages":[{"role":"user","content":"say hi"}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        if stream {
            let events = response.text().await.unwrap();
            assert!(events.contains("event: message_stop"), "{events}");
            assert!(events.contains("hello"), "{events}");
        } else {
            let message: Value = response.json().await.unwrap();
            assert_eq!(message["content"][0]["text"], "hello openai");
            assert_eq!(message["stop_reason"], "end_turn");
        }
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request["model"] == "gpt-5.6-sol")
    );
}

#[tokio::test]
async fn api_base_probe_returns_real_models() {
    let gateway = spawn_gateway("http://127.0.0.1:1".to_owned()).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{gateway}/v1"))
        .bearer_auth("gateway-key")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = response.json().await.unwrap();
    assert_eq!(value["object"], "list");
    assert!(!value["data"].as_array().unwrap().is_empty());
    let cross_origin = client
        .get(format!("{gateway}/v1"))
        .header("Origin", "https://any-app.example")
        .bearer_auth("gateway-key")
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), StatusCode::OK);
    assert_eq!(
        cross_origin.headers()["access-control-allow-origin"],
        "https://any-app.example"
    );
}

#[tokio::test]
async fn antigravity_desktop_catalog_models_stream_through_chat() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.accept_codex_oauth = false;
    let model = &mut config.providers[0].cached_models[0];
    model.context_window = Some(320_000);
    model.max_output_tokens = Some(64_000);
    model.supports_image = Some(true);
    model.supports_thinking = Some(true);
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let url = format!("{gateway}/v1/models?format=antigravity");
    if cfg!(feature = "client-auth") {
        let denied = client
            .get(&url)
            .bearer_auth("wrong-key")
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }
    let catalog: Value = client
        .get(url)
        .bearer_auth("gateway-key")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let model = &catalog["list"][0];
    assert_eq!(model["modelId"], "DeepSeek-V4-Flash-custom");
    assert_eq!(model["maxTokens"], 320_000);
    assert_eq!(model["maxOutputTokens"], 64_000);
    assert_eq!(model["supportsImages"], true);
    assert_eq!(model["supportsThinking"], true);
    let ordinary: Value = client
        .get(format!("{gateway}/v1/models"))
        .bearer_auth("gateway-key")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ordinary["object"], "list");
    assert_eq!(ordinary["data"][0]["id"], model["modelId"]);

    let response = client
        .post(format!("{gateway}/v1/chat/completions"))
        .bearer_auth("gateway-key")
        .json(&json!({"model": model["modelId"], "stream":true,
            "messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    let stream = response.text().await.unwrap();
    assert!(
        stream.contains("hello") && stream.contains("data: [DONE]"),
        "{stream}"
    );
    assert_eq!(requests.lock().unwrap()[0]["model"], "DeepSeek-V4-Flash");
}

#[tokio::test]
async fn flat_model_aliases_preserve_upstream_ids_across_http_apis() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.providers[0].cached_models = vec![ProviderModel {
        id: "org/model".to_owned(),
        ..Default::default()
    }];
    config.providers[0].selected_models = vec!["org/model".to_owned()];
    let gateway = spawn_gateway_with_config(config).await;
    let alias = format!(
        "mixin-flat-v1-{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("org/model-custom")
    );
    let client = reqwest::Client::new();
    for (path, body) in [
        (
            "chat/completions",
            json!({"model":alias,"messages":[{"role":"user","content":"hello"}],"stream":false}),
        ),
        (
            "responses",
            json!({"model":alias,"input":"hello","stream":true}),
        ),
        (
            "messages",
            json!({"model":alias,"messages":[{"role":"user","content":"hello"}],"max_tokens":32,"stream":true}),
        ),
    ] {
        let response = client
            .post(format!("{gateway}/v1/{path}"))
            .bearer_auth("gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
    }
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|body| body["model"] == "org/model"));
}

#[tokio::test]
async fn gemini_inbound_preserves_system_instructions_for_official_models() {
    let (gateway, official_requests, _, _codex_home) = spawn_gateway_with_mock_official(
        OfficialWebSocketBehavior::RejectSystemMessages,
        Duration::from_secs(2),
    )
    .await;
    let response = reqwest::Client::new()
        .post(format!(
            "{gateway}/v1beta/models/gpt-5.5:streamGenerateContent?alt=sse"
        ))
        .header("x-goog-api-key", "gateway-key")
        .json(&json!({
            "systemInstruction": {"parts": [{"text":"Answer briefly."},{"text":"Use plain text."}]},
            "contents": [{"role":"user","parts":[{"text":"Say hi."}]}]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let events = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{events}");
    assert!(events.contains("\"finishReason\":\"STOP\""), "{events}");

    let sent = official_requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0]["instructions"],
        "Answer briefly.\n\nUse plain text."
    );
    assert_eq!(
        sent[0]["input"],
        json!([
            {"type":"message","role":"user","content":[{"type":"input_text","text":"Say hi."}]}
        ])
    );
}

#[tokio::test]
async fn gemini_inbound_keeps_json_schema_unions_separate_from_native_parameters() {
    let (upstream, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let send = |declarations: Value| {
        client
            .post(format!(
                "{gateway}/v1beta/models/DeepSeek-V4-Flash-custom:generateContent"
            ))
            .header("x-goog-api-key", "gateway-key")
            .json(&json!({
                "contents":[{"role":"user","parts":[{"text":"Find a book."}]}],
                "tools":[{"functionDeclarations":declarations}]
            }))
            .send()
    };
    let schema = json!({
        "type":"object","additionalProperties":false,
        "properties":{
            "type":{"type":["string","null"],"enum":["book","article",null]},
            "limits":{"type":"array","items":{"type":["integer","number","null"]}},
            "metadata":{"type":"object","default":{"type":"literal","nullable":true}},
            "nullable":{"type":"array","items":true}
        },
        "required":["type"]
    });
    let response = send(json!([
        {"name":"find","parametersJsonSchema":schema},
        {"name":"read","parameters":{"type":"OBJECT","properties":{"id":{"type":"STRING","nullable":true}}}}
    ])).await.unwrap();
    let status = response.status();
    let reply: Value = response.json().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["candidates"][0]["finishReason"], "STOP");
    {
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded[0]["tools"][0]["function"]["parameters"], schema);
        assert!(
            !recorded[0]
                .to_string()
                .contains("__mixin_json_schema_functions")
        );
        assert_eq!(
            recorded[0]["tools"][1]["function"]["parameters"],
            json!({"type":"object","properties":{"id":{"anyOf":[{"type":"string"},{"type":"null"}]}}})
        );
    }

    for invalid in [
        json!({"name":"find","parameters":schema}),
        json!({"name":"find","parameters":{},"parametersJsonSchema":schema}),
        json!({"name":"find","parametersJsonSchema":false}),
        json!({"name":"find","parametersJsonSchema":{"type":"array"}}),
        json!({"name":"find","parametersJsonSchema":{"type":"object","properties":{"x":{"type":[]}}}}),
        json!({"name":"find","parametersJsonSchema":{"type":"object","properties":{"x":{"type":["null","null"]}}}}),
        json!({"name":"find","parametersJsonSchema":{"type":"object","properties":{"x":{"type":["string","missing"]}}}}),
    ] {
        let response = send(json!([invalid])).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{invalid}");
    }
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn gemini_native_json_schema_keeps_unions_and_null_enum_values_on_the_wire() {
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
    let client = reqwest::Client::new();
    let schema = json!({
        "type":"object","additionalProperties":false,
        "properties":{
            "rating":{"type":["integer","number","null"]},
            "kind":{"type":["string","null"],"enum":["book","null",null]},
            "nested":{"type":"array","items":true}
        },
        "required":["kind"]
    });
    let mut body = json!({
        "contents":[{"role":"user","parts":[{"text":"Find books."}]}],
        "tools":[{"functionDeclarations":[
            {"name":"lookup.books","description":"Find books","parametersJsonSchema":schema},
            {"name":"read","parameters":{"type":"OBJECT","properties":{"id":{"type":"STRING"}}}}
        ]}]
    });
    for generation in [
        None,
        Some(json!({})),
        Some(json!({"temperature":0.4,"maxOutputTokens":128})),
    ] {
        if let Some(value) = generation.as_ref() {
            body["generationConfig"] = value.clone();
        }
        let response = client
            .post(format!(
                "{gateway}/v1beta/models/gemini-2.5-pro-custom:generateContent"
            ))
            .header("x-goog-api-key", "gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let reply: Value = response.json().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["candidates"][0]["finishReason"], "STOP");
        let captured = requests.lock().unwrap();
        let sent = captured.last().unwrap();
        let declarations = &sent["tools"][0]["functionDeclarations"];
        assert_eq!(declarations[0]["name"], "lookup_books");
        assert_eq!(declarations[0]["parametersJsonSchema"], schema);
        assert!(declarations[0].get("parameters").is_none());
        assert_eq!(
            declarations[1]["parameters"]["properties"]["id"]["type"],
            "string"
        );
        assert!(declarations[1].get("parametersJsonSchema").is_none());
        assert!(!sent.to_string().contains("__mixin_json_schema_functions"));
        if let Some(generation) = generation {
            assert_eq!(sent["generationConfig"], generation);
        } else {
            assert!(sent["generationConfig"]["maxOutputTokens"].is_u64());
        }
    }
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn gemini_inbound_accepts_signed_function_response_replay() {
    // Antigravity CLI echoes the call's thoughtSignature onto the functionResponse part and
    // can send the response under either role.
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway(upstream).await;
    for (index, response_role) in ["user", "model"].into_iter().enumerate() {
        let response = reqwest::Client::new()
            .post(format!(
                "{gateway}/v1beta/models/DeepSeek-V4-Flash-custom:generateContent"
            ))
            .header("x-goog-api-key", "gateway-key")
            .json(&json!({"contents":[
                {"role":"user","parts":[{"text":"run pwd"}]},
                {"role":"model","parts":[{"functionCall":{"id":"call_1","name":"exec_command","args":{"cmd":"pwd"}},"thoughtSignature":"sig-1"}]},
                {"role":response_role,"parts":[{"functionResponse":{"id":"call_1","name":"exec_command","response":{"output":"/tmp"}},"thoughtSignature":"sig-1"}]}
            ]}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{response_role}: {text}");
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), index + 1);
        let upstream_body = sent[index].to_string();
        assert!(upstream_body.contains("tool_result"), "{upstream_body}");
        assert!(upstream_body.contains("/tmp"), "{upstream_body}");
    }
}

#[tokio::test]
async fn gemini_inbound_forwards_inline_image_after_parallel_tool_responses() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway(upstream).await;
    let image = png_data_url(16, 16);
    let (_, data) = image.split_once(',').unwrap();
    let image_result = json!({"functionResponse":{
        "id":"call_1","name":"read_file","response":{"output":"read image"}
    }});
    let image_part = json!({"inlineData":{"mimeType":"image/png","data":data}});
    let text_result = json!({"functionResponse":{
        "id":"call_2","name":"read_file","response":{"output":"read notes"}
    }});
    let client = reqwest::Client::new();
    for results in [
        vec![json!({"role":"user","parts":[image_result,image_part,text_result]})],
        vec![
            json!({"role":"user","parts":[image_result,{"inlineData":image_part["inlineData"],
                "mediaResolution":{"level":"MEDIA_RESOLUTION_HIGH"}}]}),
            json!({"role":"user","parts":[text_result]}),
        ],
    ] {
        let mut contents = vec![
            json!({"role":"user","parts":[{"text":"describe the screenshot"}]}),
            json!({"role":"model","parts":[
                {"functionCall":{"id":"call_1","name":"read_file","args":{"file_path":"clipboard.png"}}},
                {"functionCall":{"id":"call_2","name":"read_file","args":{"file_path":"notes.txt"}}}
            ]}),
        ];
        contents.extend(results);
        let response = client
            .post(format!(
                "{gateway}/v1beta/models/DeepSeek-V4-Flash-custom:streamGenerateContent?alt=sse"
            ))
            .header("x-goog-api-key", "gateway-key")
            .json(&json!({"contents":contents}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let events = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{events}");
        assert!(events.contains("\"finishReason\":\"STOP\""), "{events}");
    }

    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 2);
    for body in sent.iter() {
        let parts = body["messages"][2]["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "tool_result");
        assert_eq!(parts[0]["tool_use_id"], "call_1");
        assert_eq!(parts[1]["type"], "tool_result");
        assert_eq!(parts[1]["tool_use_id"], "call_2");
        assert_eq!(parts[2]["type"], "image");
        assert_eq!(
            parts[2]["source"],
            json!({"type":"base64","media_type":"image/png","data":data})
        );
    }
}

#[tokio::test]
async fn gemini_inbound_preserves_function_response_parts() {
    let (upstream, requests) = spawn_baidu_protocol_upstream().await;
    let mut config = test_config(upstream);
    configure_custom_headers_from_env(&mut config);
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    let gateway = spawn_gateway_with_config(config).await;
    let url = format!("{gateway}/v1beta/models/Kimi-K2.7-Code-custom");
    let client = reqwest::Client::new();
    let images = [png_data_url(12, 16), png_data_url(16, 12)];
    let make_body = |parts: Value| {
        json!({"contents":[
            {"role":"user","parts":[{"text":"compare"}]},
            {"role":"model","parts":[
                {"functionCall":{"name":"Bash","id":"a","args":{}}},
                {"functionCall":{"name":"Bash","id":"b","args":{}}}
            ]},
            {"role":"user","parts":[
                {"functionResponse":{"name":"Bash","id":"b","response":{"output":"shot"},"parts":parts},"thoughtSignature":"sig"},
                {"text":"compare these"},
                {"functionResponse":{"name":"Bash","id":"a","response":{"output":"done"},"parts":[]}}
            ]}
        ]})
    };
    let parts = images
        .iter()
        .map(|url| {
            json!({"inlineData":{
                "mimeType":"image/png","data":url.split_once(',').unwrap().1
            }})
        })
        .collect::<Vec<_>>();
    let mut body = make_body(json!(parts));
    let result = &mut body["contents"][2]["parts"][0];
    result["mediaResolution"] = json!({"level":"MEDIA_RESOLUTION_HIGH"});
    result["functionResponse"]["parts"][1]["mediaResolution"] =
        json!({"level":"MEDIA_RESOLUTION_LOW"});
    let result = client
        .post(format!("{url}:streamGenerateContent?alt=sse"))
        .header("x-goog-api-key", "gateway-key")
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = result.status();
    let stream = result.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{stream}");
    assert!(stream.contains("\"finishReason\":\"STOP\""), "{stream}");
    let sent = requests.lock().unwrap()[0]["body"]["input"].clone();
    let outputs = sent
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "function_call_output")
        .collect::<Vec<_>>();
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0]["call_id"], "b");
    assert_eq!(
        outputs[0]["output"],
        json!([
            {"type":"input_text","text":"{\"output\":\"shot\"}"},
            {"type":"input_image","image_url":images[0]},
            {"type":"input_image","image_url":images[1]}
        ])
    );
    assert_eq!(outputs[1]["call_id"], "a");
    assert_eq!(outputs[1]["output"], r#"{"output":"done"}"#);
    let mut counts = Vec::new();
    for payload in [make_body(json!([])), body] {
        let response = client
            .post(format!("{url}:countTokens"))
            .header("x-goog-api-key", "gateway-key")
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let count: Value = response.json().await.unwrap();
        counts.push(count["totalTokens"].as_u64().unwrap());
    }
    assert_eq!(counts[1] - counts[0], 2 * 4 * 258);
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn gemini_inbound_round_trips_named_function_response_images() {
    let (upstream_url, requests) = spawn_mock_gemini().await;
    let mut provider =
        codex_mixin::provider::ProviderPreset::Custom.create("gemini-plain", "fixture-key");
    provider.protocol = ProviderProtocol::GoogleGemini;
    provider.api_path = "/v1beta/models/{model}:streamGenerateContent".to_owned();
    provider.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: "gemini-2.5-pro".to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec!["gemini-2.5-pro".to_owned()];
    provider.base_url = upstream_url;
    let gateway = spawn_gateway_with_config(GatewayConfig {
        providers: vec![provider],
        ..test_config("http://127.0.0.1:1".to_owned())
    })
    .await;
    let picture = |name: &str, width, height| {
        let data = png_data_url(width, height);
        json!({"inlineData":{"displayName":name, "mimeType":"image/png",
            "data":data.split_once(',').unwrap().1}})
    };
    // References need not be in the same order as the attachments.
    let result = json!({"output":{"left":{"$ref":"a.png"},"right":{"$ref":"b.png"}}});
    let photos = json!([picture("b.png", 12, 16), picture("a.png", 16, 12)]);
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1beta/models/gemini-2.5-pro-gemini-plain:streamGenerateContent?alt=sse"))
        .header("x-goog-api-key", "gateway-key")
        .json(&json!({"contents":[
            {"role":"user","parts":[{"text":"compare"}]},
            {"role":"model","parts":[
                {"functionCall":{"name":"Bash","id":"first","args":{}}},
                {"functionCall":{"name":"Bash","id":"second","args":{}}}
            ]},
            {"role":"user","parts":[
                {"functionResponse":{"name":"Bash","id":"second","response":result,"parts":photos}},
                {"functionResponse":{"name":"Bash","id":"first","response":{"output":"done"},"parts":[]}}
            ]}
        ]}))
        .send().await.unwrap();
    let status = response.status();
    let stream = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{stream}");
    assert!(stream.contains("Hello from Gemini!"), "{stream}");
    assert!(stream.contains("\"finishReason\":\"STOP\""), "{stream}");
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let results = sent[0]["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|turn| turn["parts"].as_array().unwrap())
        .filter_map(|part| part.get("functionResponse"))
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["id"], "second");
    assert_eq!(results[0]["name"], "Bash");
    assert!(!results[0]["response"].to_string().contains("base64,"));
    assert_eq!(results[0]["response"], result);
    assert_eq!(results[0]["parts"], photos);
    assert_eq!(results[1]["id"], "first");
    assert_eq!(results[1]["response"]["output"], r#"{"output":"done"}"#);
    assert!(results[1].get("parts").is_none());
}

#[tokio::test]
async fn gemini_inbound_counts_inline_image_without_counting_base64_as_text() {
    let gateway = spawn_gateway("http://127.0.0.1:1".to_owned()).await;
    let image = png_data_url(256, 256);
    let (_, data) = image.split_once(',').unwrap();
    let response = reqwest::Client::new()
        .post(format!(
            "{gateway}/v1beta/models/DeepSeek-V4-Flash-custom:countTokens"
        ))
        .header("x-goog-api-key", "gateway-key")
        .json(&json!({"contents":[{"parts":[
            {"text":"describe the screenshot"},
            {"inlineData":{"mimeType":"image/png","data":data}}
        ]}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-codex-mixin-token-count"], "estimated");
    let body: Value = response.json().await.unwrap();
    let total = body["totalTokens"].as_u64().unwrap();
    assert!((258..2000).contains(&total), "{body}");
}

#[tokio::test]
async fn chat_limit_retains_trailing_usage_in_responses() {
    // llama-server sends the answer, the length marker and then a separate
    // usage chunk. A paired Mixin consumes the resulting Responses stream.
    let upstream = spawn_router(Router::new().route("/chat/completions", post(|| async {
        ([(header::CONTENT_TYPE, "text/event-stream")], concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"short\"},\"finish_reason\":\"length\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":36,\"completion_tokens\":4,\"total_tokens\":40}}\n\n",
            "data: [DONE]\n\n"
        ))
    }))).await;
    let mut config = test_config(upstream);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway = spawn_gateway_with_config(config).await;
    let mut bytes = reqwest::Client::new().post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({"model":"DeepSeek-V4-Flash-custom","stream":true,"input":"count","max_output_tokens":4}))
        .send().await.unwrap().error_for_status().unwrap().bytes().await.unwrap().to_vec();
    let terminal = drain_events(&mut bytes)
        .into_iter()
        .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
        .filter(|event| {
            matches!(
                event["type"].as_str(),
                Some("response.completed" | "response.incomplete" | "response.failed")
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(terminal.len(), 1);
    assert_eq!(
        terminal[0]["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    assert_eq!(terminal[0]["response"]["usage"]["total_tokens"], 40);
}

#[tokio::test]
async fn chat_endpoint_returns_json_or_sse_and_real_usage() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway(upstream).await;
    for streaming in [false, true] {
        let response = reqwest::Client::new()
            .post(format!("{gateway}/v1/chat/completions"))
            .bearer_auth("gateway-key")
            .json(&json!({"model":"DeepSeek-V4-Flash-custom","messages":[{"role":"system","content":"policy"},{"role":"user","content":"hello"}],"stream":streaming,"stream_options":{"include_usage":true}}))
            .send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .to_owned();
        let text = response.text().await.unwrap();
        if streaming {
            assert!(content_type.starts_with("text/event-stream"));
            let mut buffer = text.as_bytes().to_vec();
            let content = drain_events(&mut buffer)
                .into_iter()
                .filter(|event| event.data != "[DONE]")
                .map(|event| serde_json::from_str::<Value>(&event.data).unwrap())
                .filter_map(|value| {
                    value
                        .pointer("/choices/0/delta/content")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect::<String>();
            assert_eq!(content, "hello codex");
            assert!(text.contains("\"finish_reason\":\"stop\""));
            assert!(text.contains("\"usage\""));
            assert!(text.ends_with("data: [DONE]\n\n"));
        } else {
            assert!(content_type.starts_with("application/json"));
            let value: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["object"], "chat.completion");
            assert_eq!(value["choices"][0]["message"]["content"], "hello codex");
            assert_eq!(value["choices"][0]["finish_reason"], "stop");
            assert!(value["usage"]["total_tokens"].as_u64().unwrap() > 0);
        }
    }
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn responses_forward_multiline_data_without_dropping_empty_or_indented_lines() {
    let upstream = spawn_router(Router::new().route(
        "/v1/responses",
        post(|| async {
            let wire = concat!(
                "event: response.output_text.delta\r\n",
                "data:{\"type\":\"response.output_text.delta\",\r\n",
                ": keepalive\r\n",
                "data\r\n",
                "data:   \"delta\":\"\u{82b1}\"}\r\n",
                "data:\r\n\r\n",
                "data: {\"type\":\"response.output_text.delta\",\n",
                "data:\t\"delta\":\" world\"}\n\n",
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n",
            );
            let split = wire.find('\u{82b1}').unwrap() + 1;
            let wire = async_stream::stream! {
                yield Ok::<_, std::convert::Infallible>(&wire.as_bytes()[..split]);
                tokio::task::yield_now().await;
                yield Ok(&wire.as_bytes()[split..]);
            };
            ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(wire))
        }),
    )).await;
    let mut config = test_config(upstream);
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    let gateway = spawn_gateway_with_config(config).await;
    let mut response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&responses_request())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec();
    let frames = drain_events(&mut response);
    assert!(response.is_empty());
    assert_eq!(frames.len(), 3);
    assert_eq!(
        frames[0].event.as_deref(),
        Some("response.output_text.delta")
    );
    assert_eq!(
        frames[0].data,
        "{\"type\":\"response.output_text.delta\",\n\n  \"delta\":\"\u{82b1}\"}\n"
    );
    assert_eq!(
        frames[1].data,
        "{\"type\":\"response.output_text.delta\",\n\t\"delta\":\" world\"}"
    );
    assert_eq!(frames[2].event.as_deref(), Some("response.completed"));
}

#[tokio::test]
async fn chat_upstream_accepts_a_done_marker_with_extra_leading_whitespace() {
    for (marker, finish) in [
        ("data:  [DONE]", Some("stop")),
        ("data:\t[DONE]", Some("stop")),
        ("data: \x0c[DONE]", None),
    ] {
        let upstream = spawn_router(Router::new().route(
            "/v1/chat/completions",
            post(move || async move {
                let stop = json!({"choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":finish}],
                    "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}});
                ([(header::CONTENT_TYPE, "text/event-stream")], format!("data: {stop}\n\n{marker}\n\n"))
            }),
        )).await;
        let mut config = test_config(upstream);
        configure_openai_chat(&mut config, "/v1/chat/completions");
        let gateway = spawn_gateway_with_config(config).await;
        let wire = reqwest::Client::new()
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&responses_request())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(wire.contains("hello"), "{wire}");
        assert_eq!(
            wire.matches("event: response.completed").count(),
            1,
            "{wire}"
        );
        assert!(!wire.contains("response.failed"), "{wire}");
        assert!(wire.contains("\"total_tokens\":5"), "{wire}");
    }
}

#[tokio::test]
async fn chat_and_gemini_stream_responses_with_data_only_events() {
    let upstream = spawn_router(Router::new().route(
        "/v1/responses",
        post(|| async {
            // Some Responses providers use the default SSE event name.
            ([(header::CONTENT_TYPE, "text/event-stream")], concat!(
                "data: ", r#"{"type":"response.output_text.delta","item_id":"answer","delta":"hello"}"#, "\r\n\r\n",
                "event: message\ndata: ", r#"{"type":"response.output_text.delta","item_id":"answer","#, "\n",
                "data: ", r#""delta":" world"}"#, "\n\n",
                "data: ", r#"{"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}}"#, "\n\n"
            ))
        }),
    )).await;
    let mut config = test_config(upstream);
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    for (path, request, text_path, finish_path, usage_path, stop) in [
        (
            "/v1/chat/completions",
            json!({"model":"DeepSeek-V4-Flash-custom","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"hi"}]}),
            "/choices/0/delta/content",
            "/choices/0/finish_reason",
            "/usage/total_tokens",
            "stop",
        ),
        (
            "/v1beta/models/DeepSeek-V4-Flash-custom:streamGenerateContent?alt=sse",
            json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]}),
            "/candidates/0/content/parts/0/text",
            "/candidates/0/finishReason",
            "/usageMetadata/totalTokenCount",
            "STOP",
        ),
    ] {
        let response = client
            .post(format!("{gateway}{path}"))
            .bearer_auth("gateway-key")
            .json(&request)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let mut bytes = response.bytes().await.unwrap().to_vec();
        let events: Vec<Value> = drain_events(&mut bytes)
            .into_iter()
            .filter(|event| event.data != "[DONE]")
            .map(|event| serde_json::from_str(&event.data).unwrap())
            .collect();
        let text: String = events
            .iter()
            .filter_map(|item| item.pointer(text_path)?.as_str())
            .collect();
        assert_eq!(text, "hello world", "{path}: {events:?}");
        assert_eq!(
            events
                .iter()
                .filter(|item| item.pointer(finish_path).and_then(Value::as_str) == Some(stop))
                .count(),
            1
        );
        assert_eq!(events.last().unwrap().pointer(usage_path), Some(&json!(5)));
        assert!(events.iter().all(|item| item.get("error").is_none()));
    }
}

#[tokio::test]
async fn chat_endpoint_maps_real_function_calls() {
    let (upstream, _) = spawn_mock_upstream(MockMode::Tool).await;
    let gateway = spawn_gateway(upstream).await;
    let response = reqwest::Client::new().post(format!("{gateway}/v1/chat/completions"))
        .bearer_auth("gateway-key")
        .json(&json!({"model":"DeepSeek-V4-Flash-custom","messages":[{"role":"user","content":"read file"}],"tools":[{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}]}))
        .send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = response.json().await.unwrap();
    assert_eq!(value["choices"][0]["finish_reason"], "tool_calls");
    assert!(
        !value["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn chat_tool_parts_preserve_text_blocks_and_call_ids() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway(upstream).await;
    let blocks = json!([{"type":"text","text":"  first\nline"}, {"type":"text","text":"second  "}]);
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/chat/completions"))
        .bearer_auth("gateway-key")
        .json(&json!({"model":"DeepSeek-V4-Flash-custom","messages":[
            {"role":"user","content":"Check both reports."},
            {"role":"assistant","tool_calls":[
                {"id":"report_a","type":"function","function":{"name":"read","arguments":"{}"}},
                {"id":"report_b","type":"function","function":{"name":"read","arguments":"{}"}}
            ]},
            {"role":"tool","tool_call_id":"report_a","content":blocks},
            {"role":"tool","tool_call_id":"report_b","content":"unaltered"}
        ]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let reply: Value = response.json().await.unwrap();
    assert_eq!(reply["choices"][0]["message"]["content"], "hello codex");
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let results = sent[0]["messages"][2]["content"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["type"], "tool_result");
    assert_eq!(results[0]["tool_use_id"], "report_a");
    assert_eq!(results[0]["content"], blocks);
    assert_eq!(results[1]["type"], "tool_result");
    assert_eq!(results[1]["tool_use_id"], "report_b");
    assert_eq!(results[1]["content"], "unaltered");
}

fn chat_parallel_tool_results(model: &str, image: &str) -> Value {
    json!({"model":model,"messages":[
        {"role":"user","content":"Check the preview."},
        {"role":"assistant","content":null,"tool_calls":[
            {"id":"preview","type":"function","function":{"name":"capture","arguments":"{}"}},
            {"id":"status","type":"function","function":{"name":"check","arguments":"{}"}}
        ]},
        {"role":"tool","tool_call_id":"preview","content":[
            {"type":"text","text":"Before"},
            {"type":"image_url","image_url":{"url":image,"detail":"low"}},
            {"type":"text","text":"After"}
        ]},
        {"role":"tool","tool_call_id":"status","content":[
            {"type":"text","text":"Ready "},{"type":"text","text":"\n  {\"ok\":true}"}
        ]}
    ]})
}

async fn replay_chat_tool_results(gateway: &str, mut body: Value, expected: &str) {
    let client = reqwest::Client::new();
    for is_replay in [false, true] {
        let response = client
            .post(format!("{gateway}/v1/chat/completions"))
            .bearer_auth("gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let reply: Value = response.json().await.unwrap();
        let assistant = &reply["choices"][0]["message"];
        assert_eq!(assistant["content"], expected);
        if !is_replay {
            body["messages"].as_array_mut().unwrap().extend([
                assistant.clone(),
                json!({"role":"user","content":"Continue."}),
            ]);
        }
    }
}

#[tokio::test]
async fn chat_tool_parts_send_screenshots_after_parallel_results_once() {
    let (upstream, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway = spawn_gateway_with_config(config).await;
    let image = png_data_url(14, 11);
    let body = chat_parallel_tool_results("DeepSeek-V4-Flash-custom", &image);
    replay_chat_tool_results(&gateway, body, "hello openai").await;
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 2);
    let fresh = &sent[0]["messages"];
    assert_eq!(fresh.as_array().unwrap().len(), 5);
    assert_eq!(fresh[2]["role"], "tool");
    assert_eq!(fresh[2]["tool_call_id"], "preview");
    assert!(
        fresh[2]["content"]
            .as_str()
            .unwrap()
            .starts_with("Before\nAfter\n")
    );
    assert_eq!(
        fresh[3],
        json!({"role":"tool","tool_call_id":"status","content":"Ready \n\n  {\"ok\":true}"})
    );
    assert_eq!(fresh[4]["role"], "user");
    assert!(
        fresh[4]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("preview")
    );
    assert_eq!(fresh[4]["content"][1]["image_url"]["url"], image);
    let replay = &sent[1]["messages"];
    assert_eq!(
        replay[2]["content"],
        format!("Before\nAfter\n{TOOL_IMAGE_PLACEHOLDER}")
    );
    assert_eq!(replay[3], fresh[3]);
    assert_eq!(replay[4]["role"], "assistant");
    assert!(!replay.to_string().contains("data:image"));
}

#[tokio::test]
async fn chat_tool_parts_retain_order_and_detail_for_responses() {
    let (upstream, requests) = spawn_baidu_protocol_upstream().await;
    let mut config = test_config(upstream);
    configure_custom_headers_from_env(&mut config);
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    let gateway = spawn_gateway_with_config(config).await;
    let image = png_data_url(14, 11);
    let mut body = chat_parallel_tool_results("gpt-5.6-sol-custom", &image);
    body["stream"] = json!(true);
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/chat/completions"))
        .bearer_auth("gateway-key")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.text().await.unwrap().ends_with("data: [DONE]\n\n"));
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let input = &sent[0]["body"]["input"];
    assert_eq!(input[3]["call_id"], "preview");
    assert_eq!(
        input[3]["output"],
        json!([
            {"type":"input_text","text":"Before"},
            {"type":"input_image","image_url":image,"detail":"low"},
            {"type":"input_text","text":"After"}
        ])
    );
    assert_eq!(input[4]["call_id"], "status");
    assert_eq!(input[4]["output"][1]["text"], "\n  {\"ok\":true}");
}

#[tokio::test]
async fn chat_tool_parts_reach_gemini_as_text_and_inline_media() {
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
    let image = png_data_url(14, 11);
    let model = "gemini-2.5-pro-custom";
    replay_chat_tool_results(
        &gateway,
        chat_parallel_tool_results(model, &image),
        "Hello from Gemini!",
    )
    .await;
    let external = chat_parallel_tool_results(model, "https://example.invalid/private-fixture.png");
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/chat/completions"))
        .bearer_auth("gateway-key")
        .json(&external)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.text().await.unwrap().contains("private-fixture"));
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 2);
    let fresh = &sent[0]["contents"][2]["parts"];
    let replay = &sent[1]["contents"][2]["parts"];
    let preview = &fresh[0]["functionResponse"];
    assert_eq!(preview["id"], "preview");
    assert_eq!(preview["response"]["output"], "Before\nAfter");
    assert_eq!(
        preview["parts"],
        json!([{"inlineData":{
            "mimeType":"image/png","data":image.split_once(',').unwrap().1
        }}])
    );
    assert_eq!(
        fresh[1]["functionResponse"],
        json!({
            "id":"status","name":"check","response":{"output":"Ready \n\n  {\"ok\":true}"}
        })
    );
    assert_eq!(replay[1], fresh[1]);
    assert_eq!(
        replay[0]["functionResponse"]["response"]["output"],
        format!("Before\nAfter\n{TOOL_IMAGE_PLACEHOLDER}")
    );
    assert!(replay[0]["functionResponse"].get("parts").is_none());
}

#[tokio::test]
async fn chat_tool_parts_reject_unsupported_content_before_forwarding() {
    let (upstream, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    for part in [
        json!({"type":"encrypted_content","encrypted_content":"private-fixture"}),
        json!({"type":"text","text":"private-fixture","cache_control":{"type":"ephemeral"}}),
        json!({"type":"image_url","image_url":{"url":png_data_url(4, 4),"extra":"private-fixture"}}),
        json!({"type":"image_url","image_url":{"url":"file:///private-fixture.png"}}),
        json!({"type":"image_url","image_url":{"url":png_data_url(4, 4),"detail":{"value":"private-fixture"}}}),
    ] {
        let response = client.post(format!("{gateway}/v1/chat/completions"))
            .bearer_auth("gateway-key")
            .json(&json!({"model":"DeepSeek-V4-Flash-custom","messages":[
                {"role":"user","content":"Read."},
                {"role":"assistant","tool_calls":[{"id":"a","type":"function","function":{"name":"read","arguments":"{}"}}]},
                {"role":"tool","tool_call_id":"a","content":[{"type":"text","text":"prefix"}, part]}
            ]}))
            .send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!response.text().await.unwrap().contains("private-fixture"));
    }
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn chat_replays_deepseek_reasoning_through_responses_and_chat_upstreams() {
    for protocol in [
        ProviderProtocol::OpenAiResponses,
        ProviderProtocol::OpenAiChat,
    ] {
        let (upstream, requests) = if protocol == ProviderProtocol::OpenAiChat {
            spawn_mock_openai_chat().await
        } else {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let app = Router::new()
                .route(
                    "/responses",
                    post(
                        |State(requests): State<Arc<Mutex<Vec<Value>>>>,
                         Json(body): Json<Value>| async move {
                            requests.lock().unwrap().push(body);
                            let response = json!({"type":"response.completed","response":{
                                "id":"resp_replay","status":"completed",
                                "output":[{"id":"msg1","type":"message","role":"assistant",
                                    "content":[{"type":"output_text","text":"hello"}]}]
                            }});
                            (
                                [(header::CONTENT_TYPE, "text/event-stream")],
                                format!("event: response.completed\ndata: {response}\n\n"),
                            )
                        },
                    ),
                )
                .with_state(requests.clone());
            (spawn_router(app).await, requests)
        };
        let mut config = test_config(upstream);
        config.providers[0].protocol = protocol;
        config.providers[0].api_path = if protocol == ProviderProtocol::OpenAiChat {
            "/chat/completions"
        } else {
            "/responses"
        }
        .to_owned();
        let gateway = spawn_gateway_with_config(config).await;
        for streaming in [false, true] {
            let response = reqwest::Client::new()
                .post(format!("{gateway}/v1/chat/completions"))
                .bearer_auth("gateway-key")
                .json(&json!({
                    "model":"DeepSeek-V4-Flash-custom","stream":streaming,
                    "messages":[
                        {"role":"user","content":"Read a file."},
                        {"role":"assistant","content":null,"reasoning_content":"Inspect the file first.",
                            "tool_calls":[{"id":"cindy_call","type":"function","function":{"name":"read_file","arguments":"{}"}}]},
                        {"role":"tool","tool_call_id":"cindy_call","content":"synthetic file"}
                    ],
                    "tools":[{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}]
                }))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let text = response.text().await.unwrap();
            assert_eq!(status, StatusCode::OK, "{protocol:?}: {text}");
            assert!(text.contains("hello"), "{text}");
        }
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 2);
        for request in sent.iter() {
            if protocol == ProviderProtocol::OpenAiChat {
                let messages = request["messages"].as_array().unwrap();
                assert_eq!(messages.len(), 3);
                assert_eq!(messages[1]["reasoning_content"], "Inspect the file first.");
                assert_eq!(messages[1]["tool_calls"][0]["id"], "cindy_call");
                assert_eq!(messages[2]["tool_call_id"], "cindy_call");
            } else {
                assert_eq!(request["input"][1]["type"], "reasoning");
                assert_eq!(
                    request["input"][1]["content"][0]["text"],
                    "Inspect the file first."
                );
                assert_eq!(request["input"][2]["call_id"], "cindy_call");
                assert_eq!(request["input"][3]["call_id"], "cindy_call");
            }
        }
    }
}

#[tokio::test]
async fn chat_rejects_unsupported_semantics_before_upstream_call() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway(upstream).await;
    let response = reqwest::Client::new().post(format!("{gateway}/v1/chat/completions"))
        .bearer_auth("gateway-key")
        .json(&json!({"model":"DeepSeek-V4-Flash-custom","messages":[{"role":"user","content":"hello"}],"n":2}))
        .send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(requests.lock().unwrap().is_empty());
}

pub(crate) async fn spawn_mock_gemini() -> (String, Arc<Mutex<Vec<Value>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .fallback(post(mock_gemini_generate_content))
        .with_state(requests.clone());
    (spawn_router(app).await, requests)
}

async fn mock_gemini_generate_content(
    axum::extract::State(requests): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    assert_eq!(query.get("alt").map(String::as_str), Some("sse"));
    requests.lock().unwrap().push(body);
    let sse_body = "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hello from Gemini!\"}],\"role\":\"model\"},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":4,\"totalTokenCount\":9}}}\n\n";
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(sse_body))
        .unwrap()
}

fn gemini_choice_config(upstream: String) -> GatewayConfig {
    let mut config = test_config(upstream);
    let provider = &mut config.providers[0];
    provider.protocol = ProviderProtocol::GoogleGemini;
    provider.api_path = "/v1beta/models/{model}:streamGenerateContent".to_owned();
    provider.cached_models = vec![ProviderModel {
        id: "gemini-2.5-pro".to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec!["gemini-2.5-pro".to_owned()];
    config
}

#[tokio::test]
async fn responses_hosted_search_keeps_its_own_gemini_choice_rules() {
    let (upstream, requests) = spawn_mock_gemini().await;
    let gateway = spawn_gateway_with_config(gemini_choice_config(upstream)).await;
    let client = reqwest::Client::new();
    let mut body = json!({
        "model":"gemini-2.5-pro-custom","stream":true,"input":"news",
        "tools":[{"type":"web_search"}],"tool_choice":"auto"
    });
    let send = |body: &Value| {
        client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(body)
            .send()
    };
    let response = send(&body).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );
    // Google Search has always rejected forced tool selection here.
    body["tool_choice"] = json!("required");
    let response = send(&body).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["tools"], json!([{"googleSearch":{}}]));
    assert!(sent[0].get("toolConfig").is_none());
}

#[tokio::test]
async fn gemini_any_limits_declarations_and_preserves_the_required_choice() {
    let (upstream, requests) = spawn_mock_gemini().await;
    let gateway = spawn_gateway_with_config(gemini_choice_config(upstream)).await;
    let url =
        format!("{gateway}/v1beta/models/gemini-2.5-pro-custom:streamGenerateContent?alt=sse");
    let client = reqwest::Client::new();
    // Gemini names can be longer than the shared upstream name limit.
    let long = format!("read_{}", "document_version_".repeat(4));
    let mut body = json!({
        "contents":[{"role":"user","parts":[{"text":"check the document"}]}],
        "tools":[
            {"functionDeclarations":[{"name":"read_title"},{"name":"write_file"}]},
            {"functionDeclarations":[{"name":long}]}
        ],
        "toolConfig":{"functionCallingConfig":{"mode":"ANY"}}
    });
    for names in [json!([long]), json!([long, "read_title"])] {
        body["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"] = names;
        let response = client
            .post(&url)
            .header("x-goog-api-key", "gateway-key")
            .json(&body)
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
    }
    {
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 2);
        let single = sent[0]["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap();
        assert_eq!(single.len(), 1);
        let name = single[0]["name"].as_str().unwrap();
        assert!(name.starts_with("read_document_version_"));
        assert_ne!(name, long);
        assert_eq!(
            sent[0]["toolConfig"]["functionCallingConfig"],
            json!({"mode":"ANY","allowedFunctionNames":[name]})
        );
        let subset = sent[1]["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap();
        assert_eq!(subset.len(), 2);
        assert_eq!(subset[0]["name"], "read_title");
        assert_eq!(subset[1]["name"], name);
        assert_eq!(
            sent[1]["toolConfig"]["functionCallingConfig"],
            json!({"mode":"ANY"})
        );
    }
    for invalid in [
        json!([]),
        json!(["missing"]),
        json!(["read_title", "missing"]),
        json!([42]),
    ] {
        body["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"] = invalid;
        let response = client
            .post(&url)
            .header("x-goog-api-key", "gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    body["tools"] = json!([]);
    body["toolConfig"]["functionCallingConfig"] = json!({"mode":"ANY"});
    let response = client
        .post(&url)
        .header("x-goog-api-key", "gateway-key")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn gemini_any_restricts_chat_and_messages_to_the_selected_functions() {
    let client = reqwest::Client::new();
    let long = format!("read_{}", "document_version_".repeat(4));
    for chat in [true, false] {
        let (upstream, requests) = if chat {
            spawn_mock_openai_chat().await
        } else {
            spawn_mock_upstream(MockMode::Text).await
        };
        let mut config = test_config(upstream);
        if chat {
            configure_openai_chat(&mut config, "/chat/completions");
        }
        let gateway = spawn_gateway_with_config(config).await;
        for names in [json!([long]), json!(["summary", "title"])] {
            let response = client
                .post(format!("{gateway}/v1beta/models/DeepSeek-V4-Flash-custom:streamGenerateContent?alt=sse"))
                .header("x-goog-api-key", "gateway-key")
                .json(&json!({
                    "contents":[{"role":"user","parts":[{"text":"read the chapter"}]}],
                    "tools":[{"functionDeclarations":[
                        {"name":"title"},{"name":"edit"},{"name":"summary"},{"name":long}
                    ]}],
                    "toolConfig":{"functionCallingConfig":{"mode":"ANY","allowedFunctionNames":names}}
                }))
                .send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(
                response
                    .text()
                    .await
                    .unwrap()
                    .contains("\"finishReason\":\"STOP\"")
            );
        }
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 2);
        let path = if chat { "/function/name" } else { "/name" };
        let single = sent[0]["tools"].as_array().unwrap();
        assert_eq!(single.len(), 1);
        let wire_name = single[0].pointer(path).unwrap().as_str().unwrap();
        assert!(wire_name.starts_with("read_document_version_"));
        assert_ne!(wire_name, long);
        let choice = &sent[0]["tool_choice"];
        assert_eq!(choice["type"], if chat { "function" } else { "tool" });
        assert_eq!(choice.pointer(path).unwrap(), wire_name);
        let subset = sent[1]["tools"].as_array().unwrap();
        assert_eq!(subset.len(), 2);
        assert_eq!(subset[0].pointer(path).unwrap(), "title");
        assert_eq!(subset[1].pointer(path).unwrap(), "summary");
        if chat {
            assert_eq!(sent[1]["tool_choice"], "required");
        } else {
            assert_eq!(sent[1]["tool_choice"]["type"], "any");
        }
    }
}

#[tokio::test]
async fn gemini_json_schema_preserves_property_names_across_protocols() {
    let schema = json!({
        "type":"object",
        "properties":{
            "example":{"$ref":"#/$defs/type"},
            "nullable":{"type":"boolean"},
            "propertyOrdering":{"type":"string"}
        },
        "$defs":{"type":{"type":"string"}},
        "required":["example"]
    });
    let generation = json!({
        "responseMimeType":"application/json", "responseJsonSchema":schema,
        "maxOutputTokens":128
    });
    let body = json!({
        "contents":[{"role":"user","parts":[{"text":"Say yes."}]}],
        "generationConfig":generation
    });
    let answer = r#"{"example":"yes"}"#;
    let chat =
        json!({"choices":[{"index":0,"delta":{"content":"{\"example\":"},"finish_reason":null}]});
    let chat_stop =
        json!({"choices":[{"index":0,"delta":{"content":"\"yes\"}"},"finish_reason":"stop"}]});
    let gemini = json!({"candidates":[{"content":{"role":"model","parts":[{"text":answer}]},"finishReason":"STOP"}]});
    let done = json!({"type":"response.completed","response":{
        "id":"resp_format","status":"completed","output":[{"id":"msg_format","type":"message",
        "role":"assistant","content":[{"type":"output_text","text":answer}]}]
    }});
    for (protocol, path, wire) in [
        (
            ProviderProtocol::OpenAiChat,
            "/chat/completions",
            format!("data: {chat}\n\ndata: {chat_stop}\n\ndata: [DONE]\n\n"),
        ),
        (
            ProviderProtocol::OpenAiResponses,
            "/v1/responses",
            format!("event: response.completed\ndata: {done}\n\n"),
        ),
        (
            ProviderProtocol::AnthropicMessages,
            "/v1/messages",
            text_sse_with(answer),
        ),
        (
            ProviderProtocol::GoogleGemini,
            "/v1beta/models/{model}:streamGenerateContent",
            format!("data: {gemini}\n\n"),
        ),
    ] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let upstream = Router::new().fallback(post(move |Json(body): Json<Value>| {
            recorded.lock().unwrap().push(body);
            let wire = wire.clone();
            async move { ([(header::CONTENT_TYPE, "text/event-stream")], wire) }
        }));
        let mut config = test_config(spawn_router(upstream).await);
        config.providers[0].protocol = protocol;
        config.providers[0].api_path = path.to_owned();
        let gateway = spawn_gateway_with_config(config).await;
        let client = reqwest::Client::new();
        for action in ["generateContent", "streamGenerateContent?alt=sse"] {
            let response = client
                .post(format!(
                    "{gateway}/v1beta/models/DeepSeek-V4-Flash-custom:{action}"
                ))
                .header("x-goog-api-key", "gateway-key")
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{protocol:?} {action}");
            let frames: Vec<Value> = if action == "generateContent" {
                vec![response.json().await.unwrap()]
            } else {
                let mut bytes = response.bytes().await.unwrap().to_vec();
                let events = drain_events(&mut bytes);
                assert!(bytes.is_empty());
                events
                    .into_iter()
                    .map(|event| serde_json::from_str(&event.data).unwrap())
                    .collect()
            };
            let text: String = frames
                .iter()
                .flat_map(|frame| {
                    frame["candidates"][0]["content"]["parts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                })
                .filter_map(|part| part["text"].as_str())
                .collect();
            assert_eq!(text, answer, "{protocol:?} {action}: {frames:?}");
            assert!(frames.iter().all(|frame| frame.get("error").is_none()));
            assert_eq!(
                frames.last().unwrap()["candidates"][0]["finishReason"],
                "STOP"
            );
        }
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for sent in requests.iter() {
            assert!(sent.get("__mixin_gemini_generation_config").is_none());
            match protocol {
                ProviderProtocol::GoogleGemini => assert_eq!(sent["generationConfig"], generation),
                ProviderProtocol::OpenAiChat => {
                    assert_eq!(sent["response_format"]["type"], "json_schema");
                    let format = &sent["response_format"]["json_schema"];
                    assert_eq!(format["schema"], schema);
                    assert_eq!(format["strict"], false);
                }
                ProviderProtocol::OpenAiResponses => {
                    let format = &sent["text"]["format"];
                    assert_eq!(format["type"], "json_schema");
                    assert_eq!(format["schema"], schema);
                    assert_eq!(format["strict"], false);
                }
                ProviderProtocol::AnthropicMessages => {
                    assert_eq!(sent["output_config"]["format"]["schema"], schema)
                }
            }
        }
    }
}

#[tokio::test]
async fn gemini_rejects_incompatible_json_output_before_sending() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway(upstream).await;
    let client = reqwest::Client::new();
    for config in [
        json!({"responseMimeType":"application/json"}),
        json!({"responseJsonSchema":{"type":"object"}}),
        json!({"responseMimeType":"text/plain","responseJsonSchema":{}}),
        json!({"responseMimeType":"application/json","responseJsonSchema":[]}),
        json!({"responseMimeType":"application/json","responseSchema":{},"responseJsonSchema":{}}),
        json!({"responseMimeType":"text/x.enum"}),
    ] {
        let response = client
            .post(format!("{gateway}/v1beta/models/DeepSeek-V4-Flash-custom:generateContent"))
            .header("x-goog-api-key", "gateway-key")
            .json(&json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":config}))
            .send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{config}");
    }
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn routes_gemini_models_through_responses_provider() {
    let (upstream_url, requests) = spawn_mock_gemini().await;
    let mut provider =
        codex_mixin::provider::ProviderPreset::Custom.create("gemini-test", "test-key");
    provider.protocol = ProviderProtocol::GoogleGemini;
    // A routing fixture supplies the discovered model explicitly; presets have no seed catalog.
    provider.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: "gemini-3.8-flash-high".to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec!["gemini-3.8-flash-high".to_owned()];
    provider.base_url = upstream_url;
    provider.api_path = "/v1beta/models/{model}:streamGenerateContent".to_owned();
    let config = GatewayConfig {
        providers: vec![provider],
        ..test_config("http://127.0.0.1:1".to_owned())
    };
    let gateway = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "gemini-3.8-flash-high-gemini-test",
            "stream": true,
            "input": "say hi"
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.text().await.unwrap();
    assert!(stream.contains("response.created"), "{stream}");
    assert!(stream.contains("Hello from Gemini!"), "{stream}");
    assert!(stream.contains("response.completed"), "{stream}");

    for level in ["XHIGH", "MAX"] {
        let response = reqwest::Client::new()
            .post(format!(
                "{gateway}/v1beta/models/gemini-3.8-flash-high-gemini-test:streamGenerateContent?alt=sse"
            ))
            .header("x-goog-api-key", "gateway-key")
            .json(&json!({
                "contents":[{"role":"user","parts":[{"text":"say hi"}]}],
                "generationConfig":{"thinkingConfig":{"includeThoughts":true,"thinkingLevel":level}}
            }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let stream = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{level}: {stream}");
        assert!(stream.contains("Hello from Gemini!"), "{stream}");
    }

    let recorded = requests.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0]["contents"][0]["parts"][0]["text"], "say hi");
    for (request, level) in recorded[1..].iter().zip(["XHIGH", "MAX"]) {
        assert_eq!(
            request["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            level
        );
    }
}

async fn mock_gemini_tool_generate_content(
    axum::extract::State(requests): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    assert_eq!(query.get("alt").map(String::as_str), Some("sse"));
    let mut reqs = requests.lock().unwrap();
    let turn = reqs.len();
    reqs.push(body);
    let sse_body = if turn == 0 {
        let payload = json!({
            "response": {
                "candidates": [{
                    "content": {
                        "parts": [{
                            "functionCall": {
                                "name": "default_api__exec_command",
                                "args": { "cmd": "pwd" }
                            },
                            "thoughtSignature": "AQJyZWFsLXNpZ25hdHVyZS1ieXRlcwM="
                        }],
                        "role": "model"
                    },
                    "finishReason": "STOP"
                }]
            }
        });
        format!("data: {payload}\n\n")
    } else {
        let payload = json!({
            "response": {
                "candidates": [{
                    "content": {
                        "parts": [{
                            "text": "Done!"
                        }],
                        "role": "model"
                    },
                    "finishReason": "STOP"
                }]
            }
        });
        format!("data: {payload}\n\n")
    };
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(sse_body))
        .unwrap()
}

#[tokio::test]
async fn gemini_preserves_thought_signature_and_tool_names_across_turns() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .fallback(post(mock_gemini_tool_generate_content))
        .with_state(requests.clone());
    let upstream_url = spawn_router(app).await;

    let mut provider =
        codex_mixin::provider::ProviderPreset::Custom.create("gemini-tool-test", "test-key");
    provider.protocol = ProviderProtocol::GoogleGemini;
    // A routing fixture supplies the discovered model explicitly; presets have no seed catalog.
    provider.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: "gemini-3.8-flash-high".to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec!["gemini-3.8-flash-high".to_owned()];
    provider.base_url = upstream_url;
    provider.api_path = "/v1beta/models/{model}:streamGenerateContent".to_owned();
    let config = GatewayConfig {
        providers: vec![provider],
        ..test_config("http://127.0.0.1:1".to_owned())
    };
    let gateway = spawn_gateway_with_config(config).await;

    // Turn 1: request that produces a tool call
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "gemini-3.8-flash-high-gemini-tool-test",
            "stream": true,
            "input": "run pwd",
            "tools": [
                {
                    "type": "function",
                    "name": "exec_command",
                    "namespace": "default_api",
                    "description": "run shell command",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "cmd": { "type": "string" }
                        }
                    }
                }
            ]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let stream_text = response.text().await.unwrap();
    let mut call_id = String::new();
    for line in stream_text.lines() {
        if let Some(data) = line.strip_prefix("data: ")
            && let Ok(val) = serde_json::from_str::<Value>(data)
            && val.get("type").and_then(Value::as_str) == Some("response.output_item.added")
            && val["item"]["type"] == "function_call"
        {
            call_id = val["item"]["call_id"].as_str().unwrap().to_owned();
        }
    }
    assert!(
        call_id.starts_with("call_default_api__exec_command_ts_"),
        "call_id was: {call_id}"
    );

    // Turn 2: send function call and output back
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "gemini-3.8-flash-high-gemini-tool-test",
            "stream": true,
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": "run pwd"
                },
                {
                    "type": "function_call",
                    "call_id": call_id,
                    "name": "exec_command",
                    "namespace": "default_api",
                    "arguments": "{\"cmd\":\"pwd\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": "/home/clf"
                }
            ]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let stream_text = response.text().await.unwrap();
    assert!(stream_text.contains("Done!"), "{stream_text}");

    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);

    // Verify Turn 2 upstream request structure
    let turn2 = &reqs[1];
    let model_part = &turn2["contents"][1]["parts"][0];
    assert_eq!(
        model_part["functionCall"]["id"],
        "call_default_api__exec_command"
    );
    assert_eq!(
        model_part["functionCall"]["name"],
        "default_api__exec_command"
    );
    assert_eq!(
        model_part["thoughtSignature"],
        "AQJyZWFsLXNpZ25hdHVyZS1ieXRlcwM="
    );

    let user_part = &turn2["contents"][2]["parts"][0];
    assert_eq!(
        user_part["functionResponse"]["id"],
        "call_default_api__exec_command"
    );
    assert_eq!(
        user_part["functionResponse"]["name"],
        "default_api__exec_command"
    );
    assert_eq!(
        user_part["functionResponse"]["response"]["output"],
        "/home/clf"
    );
}

async fn mock_gemini_dispatcher_generate_content(
    axum::extract::State(requests): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    assert_eq!(query.get("alt").map(String::as_str), Some("sse"));
    requests.lock().unwrap().push(body);
    let payload = json!({
        "response": {
            "candidates": [{
                "content": {
                    "parts": [{
                        "functionCall": {
                            "name": "mixin_call_loaded_tool",
                            "args": {
                                "name": "list_events",
                                "arguments": { "calendar": "primary" }
                            }
                        }
                    }],
                    "role": "model"
                },
                "finishReason": "STOP"
            }]
        }
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(format!("data: {payload}\n\n")))
        .unwrap()
}

#[tokio::test]
async fn gemini_tool_search_keeps_declarations_stable_with_dispatcher() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .fallback(post(mock_gemini_dispatcher_generate_content))
        .with_state(requests.clone());
    let upstream_url = spawn_router(app).await;

    let mut provider =
        codex_mixin::provider::ProviderPreset::Custom.create("gemini-dispatch-test", "test-key");
    provider.protocol = ProviderProtocol::GoogleGemini;
    provider.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: "gemini-3.8-flash-high".to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec!["gemini-3.8-flash-high".to_owned()];
    provider.base_url = upstream_url;
    provider.api_path = "/v1beta/models/{model}:streamGenerateContent".to_owned();
    let config = GatewayConfig {
        providers: vec![provider],
        ..test_config("http://127.0.0.1:1".to_owned())
    };
    let gateway = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "gemini-3.8-flash-high-gemini-dispatch-test",
            "stream": true,
            "input": [
                {"type": "message", "role": "user", "content": "find tools"},
                {"type": "tool_search_call", "execution": "client", "call_id": "search_1", "arguments": {"query": "calendar"}},
                {"type": "tool_search_output", "execution": "client", "call_id": "search_1", "status": "completed", "tools": [{
                    "type": "function",
                    "name": "list_events",
                    "description": "List calendar events.",
                    "parameters": {"type": "object", "properties": {"calendar": {"type": "string"}}}
                }]}
            ],
            "tools": [{"type": "tool_search", "execution": "client"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let stream_text = response.text().await.unwrap();
    let mut called_name = String::new();
    let mut called_arguments = String::new();
    for line in stream_text.lines() {
        if let Some(data) = line.strip_prefix("data: ")
            && let Ok(val) = serde_json::from_str::<Value>(data)
        {
            match val.get("type").and_then(Value::as_str) {
                Some("response.output_item.added") if val["item"]["type"] == "function_call" => {
                    called_name = val["item"]["name"].as_str().unwrap().to_owned();
                }
                Some("response.function_call_arguments.delta") => {
                    called_arguments.push_str(val["delta"].as_str().unwrap_or(""));
                }
                _ => {}
            }
        }
    }
    assert_eq!(called_name, "list_events", "{stream_text}");
    let arguments: Value = serde_json::from_str(&called_arguments).unwrap();
    assert_eq!(arguments, json!({"calendar": "primary"}));

    let recorded = requests.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    let declarations = recorded[0]["tools"][0]["functionDeclarations"]
        .as_array()
        .unwrap();
    assert!(
        declarations
            .iter()
            .any(|declaration| declaration["name"] == "mixin_call_loaded_tool"),
        "{declarations:?}"
    );
    assert!(
        declarations
            .iter()
            .all(|declaration| declaration["name"] != "list_events"),
        "{declarations:?}"
    );
}

async fn mock_gemini_namespaced_dispatcher_generate_content(
    axum::extract::State(requests): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    assert_eq!(query.get("alt").map(String::as_str), Some("sse"));
    requests.lock().unwrap().push(body);
    let payload = json!({
        "response": {
            "candidates": [{
                "content": {
                    "parts": [{
                        "functionCall": {
                            "name": "mixin_call_loaded_tool",
                            "args": {
                                "name": "list_events",
                                "namespace": "mcp__shelf",
                                "arguments": { "calendar": "primary" }
                            }
                        }
                    }],
                    "role": "model"
                },
                "finishReason": "STOP"
            }]
        }
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(format!("data: {payload}\n\n")))
        .unwrap()
}

#[tokio::test]
async fn gemini_tool_search_dispatcher_preserves_namespace() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .fallback(post(mock_gemini_namespaced_dispatcher_generate_content))
        .with_state(requests.clone());
    let upstream_url = spawn_router(app).await;

    let mut provider =
        codex_mixin::provider::ProviderPreset::Custom.create("gemini-namespace-test", "test-key");
    provider.protocol = ProviderProtocol::GoogleGemini;
    provider.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: "gemini-3.8-flash-high".to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec!["gemini-3.8-flash-high".to_owned()];
    provider.base_url = upstream_url;
    provider.api_path = "/v1beta/models/{model}:streamGenerateContent".to_owned();
    let config = GatewayConfig {
        providers: vec![provider],
        ..test_config("http://127.0.0.1:1".to_owned())
    };
    let gateway = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "gemini-3.8-flash-high-gemini-namespace-test",
            "stream": true,
            "input": [
                {"type": "message", "role": "user", "content": "find tools"},
                {"type": "tool_search_call", "execution": "client", "call_id": "search_1", "arguments": {"query": "shelf"}},
                {"type": "tool_search_output", "execution": "client", "call_id": "search_1", "status": "completed", "tools": [{
                    "type": "namespace",
                    "name": "mcp__shelf",
                    "description": "Shelf tools",
                    "tools": [{
                        "type": "function",
                        "name": "list_events",
                        "description": "List shelf events.",
                        "parameters": {"type": "object", "properties": {"calendar": {"type": "string"}}}
                    }]
                }]}
            ],
            "tools": [{"type": "tool_search", "execution": "client"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let stream_text = response.text().await.unwrap();
    let mut called_name = String::new();
    let mut called_namespace = String::new();
    for line in stream_text.lines() {
        if let Some(data) = line.strip_prefix("data: ")
            && let Ok(val) = serde_json::from_str::<Value>(data)
            && val.get("type").and_then(Value::as_str) == Some("response.output_item.added")
            && val["item"]["type"] == "function_call"
        {
            called_name = val["item"]["name"].as_str().unwrap().to_owned();
            called_namespace = val["item"]["namespace"].as_str().unwrap_or("").to_owned();
        }
    }
    assert_eq!(called_name, "list_events", "{stream_text}");
    assert_eq!(called_namespace, "mcp__shelf", "{stream_text}");

    let recorded = requests.lock().unwrap();
    let declarations = recorded[0]["tools"][0]["functionDeclarations"]
        .as_array()
        .unwrap();
    assert!(
        declarations
            .iter()
            .any(|declaration| declaration["name"] == "mixin_call_loaded_tool")
    );
    assert!(
        declarations
            .iter()
            .all(|declaration| declaration["name"] != "mcp__shelf__list_events"),
        "{declarations:?}"
    );
}
async fn mock_gemini_corrupted_sig_content(
    axum::extract::State(requests): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    assert_eq!(query.get("alt").map(String::as_str), Some("sse"));
    let mut reqs = requests.lock().unwrap();
    let attempt = reqs.len();
    reqs.push(body.clone());
    if attempt == 0 {
        Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"error":{"code":400,"message":"Corrupted thought signature.","status":"INVALID_ARGUMENT"}}"#,
            ))
            .unwrap()
    } else {
        let parts = body["request"]["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(
            parts[0]["thoughtSignature"],
            "skip_thought_signature_validator"
        );
        let payload = json!({
            "response": {
                "candidates": [{
                    "content": {
                        "parts": [{
                            "text": "Self-healed successfully!"
                        }],
                        "role": "model"
                    },
                    "finishReason": "STOP"
                }]
            }
        });
        Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(format!("data: {payload}\n\n")))
            .unwrap()
    }
}

#[tokio::test]
async fn gemini_recovers_from_corrupted_thought_signature() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .fallback(post(mock_gemini_corrupted_sig_content))
        .with_state(requests.clone());
    let upstream_url = spawn_router(app).await;

    let mut provider =
        codex_mixin::provider::ProviderPreset::Custom.create("gemini-corrupted-test", "test-key");
    provider.protocol = ProviderProtocol::GoogleGemini;
    // A routing fixture supplies the discovered model explicitly; presets have no seed catalog.
    provider.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: "gemini-3.8-flash-high".to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec!["gemini-3.8-flash-high".to_owned()];
    provider.base_url = upstream_url;
    provider.api_path = "/v1internal:streamGenerateContent".to_owned();
    let config = GatewayConfig {
        providers: vec![provider],
        ..test_config("http://127.0.0.1:1".to_owned())
    };
    let gateway = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "gemini-3.8-flash-high-gemini-corrupted-test",
            "stream": true,
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": "run pwd"
                },
                {
                    "type": "function_call",
                    "call_id": "call_1_ts_corrupted",
                    "name": "exec_command",
                    "namespace": "default_api",
                    "arguments": "{\"cmd\":\"pwd\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1_ts_corrupted",
                    "output": "/home/clf"
                }
            ]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let stream_text = response.text().await.unwrap();
    assert!(
        stream_text.contains("Self-healed successfully!"),
        "{stream_text}"
    );

    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 2, "must have retried once after 400");
}

#[tokio::test]
async fn gemini_keeps_nullable_tool_schema_fields_from_both_http_inputs() {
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
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{gateway}/v1beta/models/gemini-2.5-pro-custom:streamGenerateContent?alt=sse"))
        .header("x-goog-api-key","gateway-key")
        .json(&json!({
            "contents":[{"role":"user","parts":[{"text":"format the list"}]}],
            "tools":[{"functionDeclarations":[{"name":"format_list","parameters":{
                "type":"OBJECT","required":["type"],"properties":{
                    "type":{"type":"STRING","format":"enum","nullable":true,"description":"Layout","enum":["short","long"]},
                    "nullable":{"type":"ARRAY","nullable":true,"items":{
                        "type":"OBJECT","required":["id"],"properties":{"id":{"type":"INTEGER","nullable":true}}
                    }},
                    "plain":{"type":"BOOLEAN"}
                }
            }}]}]
        })).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("\"finishReason\":\"STOP\"")
    );

    let response = client.post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model":"gemini-2.5-pro-custom","stream":true,"input":"caption the list",
            "tools":[{"type":"function","name":"caption","parameters":{
                "type":"object","properties":{
                    "caption":{"anyOf":[{"type":"null"},{"type":"string"}],"description":"Caption","default":null},
                    "title":{"type":"string","anyOf":[{"type":"string"},{"type":"null"}]}
                }
            }}]
        })).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );

    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 2);
    let parameters = &sent[0]["tools"][0]["functionDeclarations"][0]["parameters"];
    assert_eq!(parameters["required"], json!(["type"]));
    let fields = &parameters["properties"];
    assert_eq!(
        fields["type"],
        json!({"type":"string","format":"enum","nullable":true,"description":"Layout","enum":["short","long"]})
    );
    assert_eq!(
        fields["nullable"],
        json!({"type":"array","nullable":true,"items":{
            "type":"object","required":["id"],"properties":{"id":{"type":"integer","nullable":true}}
        }})
    );
    assert_eq!(fields["plain"], json!({"type":"boolean"}));
    let other = &sent[1]["tools"][0]["functionDeclarations"][0]["parameters"];
    assert_eq!(other["properties"]["title"], json!({"type":"string"}));
    assert_eq!(
        other["properties"]["caption"],
        json!({"type":"string","nullable":true,"description":"Caption"})
    );
}

#[tokio::test]
async fn gemini_keeps_mid_history_developer_messages_out_of_the_system_block() {
    // Only the leading run of developer messages is a system prompt. A client
    // that appends one mid-history every turn (Codex's `<workspace_context>`)
    // must extend the transcript instead of rewriting the cached prefix.
    let (upstream_url, requests) = spawn_mock_gemini().await;
    let mut provider =
        codex_mixin::provider::ProviderPreset::Custom.create("gemini-plain", "fixture-key");
    provider.protocol = ProviderProtocol::GoogleGemini;
    provider.api_path = "/v1beta/models/{model}:streamGenerateContent".to_owned();
    provider.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: "gemini-2.5-pro".to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec!["gemini-2.5-pro".to_owned()];
    provider.base_url = upstream_url;
    let gateway = spawn_gateway_with_config(GatewayConfig {
        providers: vec![provider],
        ..test_config("http://127.0.0.1:1".to_owned())
    })
    .await;

    let client = reqwest::Client::new();
    let mut input = vec![json!({"type": "message", "role": "user", "content": "first turn"})];
    for round in 0..2 {
        let response = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("thread-id", "developer-history-thread")
            .json(&json!({
                "model": "gemini-2.5-pro-gemini-plain",
                "stream": true,
                "instructions": "SYSTEM-RULES",
                "input": input.clone(),
            }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let output = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{output}");
        input.push(json!({"type": "message", "role": "assistant", "content": "ok"}));
        input.push(json!({
            "type": "message",
            "role": "developer",
            "content": format!("WORKSPACE-CONTEXT-{round}")
        }));
        input.push(json!({"type": "message", "role": "user", "content": format!("turn {round}")}));
    }

    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 2, "two rounds must reach the provider");
    let system = |request: &Value| request["systemInstruction"].clone();
    assert_eq!(
        system(&reqs[0])["parts"],
        json!([{"text": "SYSTEM-RULES"}]),
        "the leading instructions own the system block: {}",
        reqs[0]
    );
    assert_eq!(
        system(&reqs[0]),
        system(&reqs[1]),
        "a mid-history developer message must not rewrite the system block"
    );
    let contents = |request: &Value| -> String {
        request["contents"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .flat_map(|content| content["parts"].as_array().into_iter().flatten())
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let second = contents(&reqs[1]);
    assert!(
        second.contains("WORKSPACE-CONTEXT-0"),
        "the appended developer message rides with the messages: {second}"
    );
    assert!(second.contains("first turn"), "{second}");
    let holder = reqs[1]["contents"]
        .as_array()
        .expect("contents must be an array")
        .iter()
        .find(|content| {
            content["parts"].as_array().is_some_and(|parts| {
                parts
                    .iter()
                    .any(|part| part["text"].as_str() == Some("WORKSPACE-CONTEXT-0"))
            })
        })
        .expect("the developer text must ride in contents");
    assert_eq!(
        holder["role"], "user",
        "a history message may only join a user turn, never a Gemini role of its own: {}",
        reqs[1]
    );
}
