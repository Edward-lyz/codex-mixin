use super::*;

#[tokio::test]
async fn forwards_thinking_and_anthropic_server_web_search() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::WebSearchRetry).await;
    let mut config = test_config(upstream_url);
    config.thinking_mode = ThinkingMode::Auto;
    config.enable_web_search_tool = true;
    config.web_search_max_uses = Some(1);
    let capability_dir = tempfile::tempdir().unwrap();
    let capabilities = WebSearchCapabilities::load(
        capability_dir.path().join("web-search-capabilities.json"),
        &config,
    )
    .unwrap();
    let mut models = vec![ModelInfo {
        id: "Claude Sonnet 5-custom".to_owned(),
        ..ModelInfo::default()
    }];
    let registry = ProviderRegistry::new(config.providers.clone()).unwrap();
    capabilities
        .probe_models(&mut models, &config, &registry, true)
        .await
        .unwrap();
    let probe_requests = requests.lock().unwrap().clone();
    assert_eq!(probe_requests.len(), 1);
    assert_eq!(probe_requests[0]["tools"].as_array().unwrap().len(), 2);
    assert_eq!(probe_requests[0]["tool_choice"]["type"], "tool");
    assert_eq!(probe_requests[0]["tool_choice"]["name"], "web_search");
    assert_eq!(probe_requests[0]["tools"][0]["name"], "web_search");
    assert_eq!(
        probe_requests[0]["tools"][1]["name"],
        "codex_mixin_probe_noop"
    );
    requests.lock().unwrap().clear();
    let state = AppState::with_web_search_capabilities(config, capabilities).unwrap();
    let gateway_url = spawn_router(router(state)).await;
    let client = reqwest::Client::new();
    let mut request = responses_request();
    request["model"] = json!("Claude Sonnet 5-custom");
    request["reasoning"] = json!({"effort": "xhigh"});
    request["input"] = json!([
        {"type":"message","role":"developer","content":[{"type":"input_text","text":"dev rules"}]},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Teach me KDA attention"}]},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"KDA keeps a recurrent matrix state."}]},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Continue polishing the lesson"}]}
    ]);
    request["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"web_search","external_web_access":true}));

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("response.completed"));
    assert!(body.contains("\"type\":\"web_search_call\""));
    assert!(body.contains("\"query\":\"OpenAI Codex\""));

    let supported_requests = requests.lock().unwrap().clone();
    assert_eq!(supported_requests.len(), 2);
    assert_ne!(supported_requests[0]["tool_choice"]["type"], "tool");
    assert_eq!(supported_requests[1]["tool_choice"]["type"], "tool");
    assert_eq!(supported_requests[1]["tool_choice"]["name"], "web_search");
    let upstream_request = supported_requests[1].clone();
    assert_eq!(upstream_request["thinking"]["type"], "adaptive");
    assert_eq!(upstream_request["output_config"]["effort"], "max");
    assert_eq!(upstream_request["system"].as_array().unwrap().len(), 2);
    assert_eq!(upstream_request["messages"].as_array().unwrap().len(), 3);
    assert_eq!(
        upstream_request["messages"][0]["content"][0]["text"],
        "Teach me KDA attention"
    );
    assert_eq!(
        upstream_request["messages"][2]["content"][0]["text"],
        "Continue polishing the lesson"
    );
    assert_eq!(upstream_request["tools"].as_array().unwrap().len(), 2);
    assert_eq!(upstream_request["tools"][0]["name"], "exec_command");
    assert_eq!(upstream_request["tools"][1]["type"], "web_search_20250305");
    assert_eq!(upstream_request["tools"][1]["name"], "web_search");
    assert_eq!(upstream_request["tools"][1]["max_uses"], 1);
    assert!(upstream_request["tools"][1].get("input_schema").is_none());

    let mut unsupported_request = responses_request();
    unsupported_request["model"] = json!("DeepSeek-V4-Flash-custom");
    unsupported_request["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"web_search","external_web_access":true}));
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&unsupported_request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();

    let upstream_request = requests.lock().unwrap()[2].clone();
    assert_eq!(upstream_request["tools"].as_array().unwrap().len(), 1);
    assert_ne!(upstream_request["tools"][0]["name"], "web_search");
}

#[tokio::test]
async fn proxies_codex_image_generation_to_official_backend() {
    let (upstream_url, upstream_requests) = spawn_mock_upstream(MockMode::Text).await;
    let (official_url, official_requests, auth_headers, account_headers, _, _) =
        spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let mut config = test_config(upstream_url);
    config.providers[0].preset_id = Some("baidu-oneapi".to_owned());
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
    let request = json!({
        "prompt": "draw the Codex logo",
        "model": "gpt-image-2",
        "background": "auto",
        "quality": "auto",
        "size": "auto"
    });

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .bearer_auth("gateway-key")
        .header("x-codex-originator", "codex_cli_rs")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["data"][0]["b64_json"], "b2ZmaWNpYWwtaW1hZ2U=");
    assert!(upstream_requests.lock().unwrap().is_empty());
    assert_eq!(official_requests.lock().unwrap().as_slice(), &[request]);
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
async fn proxies_codex_image_edits_to_official_backend() {
    let (upstream_url, _) = spawn_mock_upstream(MockMode::Text).await;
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
    let request = json!({
        "images": [{"image_url":"data:image/png;base64,aW1hZ2U="}],
        "prompt": "add a blue border",
        "model": "gpt-image-2",
        "background": "auto",
        "quality": "auto",
        "size": "auto"
    });

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/edits"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(official_requests.lock().unwrap().as_slice(), &[request]);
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
async fn keeps_webp_transparency_when_preparing_vision_history() {
    // An all-white overlay is visible only through its alpha channel. A white
    // JPEG would be much smaller while erasing the whole diagram.
    let mut seed = 31_u32;
    let overlay = image::RgbaImage::from_fn(64, 48, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        image::Rgba([255, 255, 255, seed.to_be_bytes()[0]])
    });
    let mut webp = std::io::Cursor::new(Vec::new());
    overlay
        .write_to(&mut webp, image::ImageFormat::WebP)
        .unwrap();
    let webp = webp.into_inner();
    let data = base64::engine::general_purpose::STANDARD.encode(&webp);
    let (gateway, requests, _, _home) = spawn_gateway_with_mock_official(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let body = json!({
        "model":"gpt-5.5","stream":true,
        "input":[{"type":"message","role":"user","content":[
            {"type":"input_image","image_url":format!("data:image/webp;base64,{data}")}
        ]}]
    });
    for _ in 0..2 {
        let response = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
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
                .contains("response.completed")
        );
    }
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["input"], sent[1]["input"]);
    let url = sent[0]["input"][0]["content"][0]["image_url"]
        .as_str()
        .unwrap();
    let (prefix, encoded) = url.split_once(";base64,").unwrap();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    assert!(bytes.len() <= webp.len());
    assert_eq!(
        prefix,
        format!(
            "data:{}",
            image::guess_format(&bytes).unwrap().to_mime_type()
        )
    );
    let received = image::load_from_memory(&bytes).unwrap().into_rgba8();
    assert_eq!(received.dimensions(), overlay.dimensions());
    assert!(
        received
            .pixels()
            .zip(overlay.pixels())
            .all(|(a, b)| a[3] == b[3])
    );
}

#[tokio::test]
async fn official_quota_reserve_stops_the_account_before_dispatch_and_allows_failover() {
    let (custom, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(custom);
    let home = tempfile::tempdir().unwrap();
    let auth = home.path().join("auth.json");
    std::fs::write(
        &auth,
        r#"{"tokens":{"access_token":"fixture","account_id":"account-1"}}"#,
    )
    .unwrap();
    configure_default_official_fixture(&mut config, auth.clone());
    let reads = Arc::new(AtomicUsize::new(0));
    let sends = Arc::new(AtomicUsize::new(0));
    let read = reads.clone();
    let send = sends.clone();
    let upstream = Router::new()
        .route("/backend-api/wham/usage", get(move |headers: HeaderMap| async move {
            assert_eq!(headers["chatgpt-account-id"], "account-1");
            read.fetch_add(1, Ordering::SeqCst);
            if headers[header::AUTHORIZATION] == "Bearer refreshed-fixture" {
                return Json(json!({
                    "rate_limit":{
                        "primary_window":{"used_percent":98.99},
                        "secondary_window":{"used_percent":100,"reset_at":1}
                    },
                    "additional_rate_limits":[{"limit_name":"other-feature","rate_limit":{
                        "primary_window":{"used_percent":100}
                    }}]
                }));
            }
            assert_eq!(headers[header::AUTHORIZATION], "Bearer fixture");
            Json(json!({"rate_limit":{
                "primary_window":{"used_percent": 40},
                "secondary_window":{"used_percent": 99, "reset_at": chrono::Utc::now().timestamp()+3600}
            }}))
        }))
        .route("/backend-api/codex/responses", post(move || async move {
            send.fetch_add(1, Ordering::SeqCst);
            Json(json!({"id":"resp_allowed","status":"completed"}))
        }));
    config.official_responses_url = format!(
        "{}/backend-api/codex/responses",
        spawn_router(upstream).await
    );
    config.failover_routes = vec![FailoverRoute {
        source: "official:gpt-5.6".into(),
        fallbacks: vec!["gpt-5.5-custom".into()],
        ..Default::default()
    }];
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let submit = async |model: &str| {
        let mut body = responses_request();
        body["model"] = json!(model);
        client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap()
    };
    let (one, two) = tokio::join!(submit("official:gpt-5.5"), submit("official:gpt-5.5"));
    for response in [one, two] {
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "insufficient_quota"
        );
    }
    let mut handshake = format!("{}/v1/responses", gateway.replace("http://", "ws://"))
        .into_client_request()
        .unwrap();
    handshake
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    let (mut socket, _) = connect_async(handshake).await.unwrap();
    let mut body = responses_request();
    body["type"] = json!("response.create");
    body["model"] = json!("official:gpt-5.5");
    socket
        .send(WsMessage::Text(body.to_string().into()))
        .await
        .unwrap();
    let frames = websocket_response_frames(&mut socket).await;
    let failure: Value = serde_json::from_str(&frames[0]).unwrap();
    assert_eq!(failure["type"], "response.failed");
    assert_eq!(
        failure["response"]["error"]["type"], "insufficient_quota",
        "{failure}"
    );
    let fallback = submit("official:gpt-5.6").await.text().await.unwrap();
    assert!(fallback.contains("failover_status"), "{fallback}");
    assert!(fallback.contains("response.completed"), "{fallback}");
    assert_eq!(requests.lock().unwrap()[0]["model"], "gpt-5.5");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(sends.load(Ordering::SeqCst), 0);

    // Re-authorizing invalidates the cached denial immediately. An expired
    // window and an unrelated feature must not block a 1.01% allowance.
    std::fs::write(
        &auth,
        r#"{"tokens":{"access_token":"refreshed-fixture","account_id":"account-1"}}"#,
    )
    .unwrap();
    let allowed = submit("official:gpt-5.5").await;
    assert_eq!(allowed.status(), StatusCode::OK);
    assert_eq!(allowed.json::<Value>().await.unwrap()["id"], "resp_allowed");
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    assert_eq!(sends.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn official_http_failure_names_the_bound_provider_without_account_or_reply_data() {
    // This test and the two loopback routers run on the same current-thread
    // runtime. Scope the subscriber to this thread, never to the test process.
    for context_enabled in [false, true] {
        let (mut config, requests, _, _home) = mock_official_gateway_config(
            OfficialWebSocketBehavior::RateLimitedHttp,
            Duration::from_secs(30),
        )
        .await;
        config.context.enabled = context_enabled;
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(Mutex::new(log.reopen().unwrap()))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let gateway = spawn_gateway_with_config(config).await;
        let mut request = responses_request();
        request["model"] = json!("official:gpt-5.5-codex");
        let response = reqwest::Client::new()
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["message"],
            "slow down"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
        let text = std::fs::read_to_string(log.path()).unwrap();
        let mut failures = text
            .lines()
            .filter(|line| line.contains("provider_attempt_failed"));
        let line = failures
            .next()
            .expect("missing official attempt diagnostic");
        assert!(failures.next().is_none());
        assert!(line.contains("provider_id=\"openai\""), "{line}");
        assert!(
            line.contains("upstream_model_id=\"gpt-5.5-codex\""),
            "{line}"
        );
        assert!(line.contains("http_status=429"), "{line}");
        assert!(line.contains("error_kind=\"rate_limited\""), "{line}");
        for marker in ["account-1", "codex-oauth-token", "gateway-key", "slow down"] {
            assert!(!text.contains(marker), "private fixture in gateway log");
        }
    }
}

#[tokio::test]
async fn routes_auto_review_to_official_http_backend() {
    let (gateway_url, official_requests, _, _codex_home) = spawn_gateway_with_mock_official(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(2),
    )
    .await;
    let mut request = responses_request();
    request["model"] = json!("codex-auto-review");

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    request["store"] = json!(false);
    assert_eq!(official_requests.lock().unwrap().as_slice(), &[request]);
}

#[tokio::test]
async fn codex_thread_title_mapping_routes_http_and_websocket_without_official_quota() {
    for (websocket, provided_schema, string_input) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, false, true),
    ] {
        let (upstream_url, upstream_requests) = spawn_mock_upstream(MockMode::Text).await;
        let (official_url, official_requests, _, _, _, _) =
            spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
        let mut config = test_config(upstream_url);
        config.official_responses_url = format!("{official_url}/v1/responses");
        config.providers[0].codex_thread_title_model = Some("DeepSeek-V4-Flash".to_owned());
        config.enable_web_search_tool = true;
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
        let mut body = responses_request();
        body["model"] = json!("gpt-6-luna");
        body["client_metadata"] = json!({"x-codex-turn-metadata":json!({"thread_source":"thread_title","turn_trigger":"thread_title"}).to_string()});
        body["tool_choice"] = json!("required");
        body["text"] = json!({"verbosity":"low"});
        body["input"].as_array_mut().unwrap().extend([
            json!({"type":"configuration_update","text":{"format":{"type":"text"}}}),
            json!({"type":"additional_tools","tools":[{"type":"function","name":"inherited_exec","parameters":{"type":"object"}}]}),
            json!({"type":"tool_search_output","execution":"client","call_id":"search-1","tools":[{"type":"function","name":"discovered_exec","parameters":{"type":"object"}}]}),
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"Output the title as plain text with no surrounding quotes or backticks."}]}),
        ]);
        if provided_schema {
            body["input"][2]["text"]["format"] = json!({
                "type":"json_schema", "name":"client_title", "strict":true,
                "schema":{
                    "type":"object",
                    "properties":{
                        "title":{"type":"string","minLength":1,"maxLength":36},
                        "description":{"type":"string","minLength":1}
                    },
                    "required":["title","description"],
                    "additionalProperties":false
                }
            });
        }
        if string_input {
            body["input"] = json!("Output the title as plain text.");
        }
        let response = if websocket {
            let mut handshake = format!(
                "{}/v1/responses",
                gateway_url.replacen("http://", "ws://", 1)
            )
            .into_client_request()
            .unwrap();
            handshake
                .headers_mut()
                .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
            let (mut socket, _) = connect_async(handshake).await.unwrap();
            body["type"] = json!("response.create");
            socket
                .send(WsMessage::Text(body.to_string().into()))
                .await
                .unwrap();
            websocket_response_frames(&mut socket).await.join("\n")
        } else {
            reqwest::Client::new()
                .post(format!("{gateway_url}/v1/responses"))
                .bearer_auth("gateway-key")
                .json(&body)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        };
        assert!(response.contains("response.completed"), "{response}");
        assert!(
            response.contains("gpt-6-luna"),
            "client-facing model must be preserved: {response}"
        );
        assert_eq!(upstream_requests.lock().unwrap().len(), 1);
        assert_eq!(
            upstream_requests.lock().unwrap()[0]["model"],
            "DeepSeek-V4-Flash"
        );
        let upstream = upstream_requests.lock().unwrap()[0].clone();
        assert!(upstream.get("tools").is_none(), "{upstream}");
        assert!(upstream.get("tool_choice").is_none(), "{upstream}");
        assert_eq!(upstream["output_config"]["format"]["type"], "json_schema");
        let schema = &upstream["output_config"]["format"]["schema"];
        assert_eq!(schema["required"], json!(["title", "description"]));
        assert_eq!(
            schema["properties"]["title"]["maxLength"],
            if provided_schema { 36 } else { 60 }
        );
        assert_eq!(schema["additionalProperties"], false);
        let title_instructions = upstream["system"].as_array().unwrap().last().unwrap()["text"]
            .as_str()
            .unwrap();
        assert!(title_instructions.contains("ONLY a valid JSON object"));
        assert!(title_instructions.contains("Do not call any tools"));
        assert!(title_instructions.contains(&format!(
            "\"maxLength\":{}",
            if provided_schema { 36 } else { 60 }
        )));
        assert!(
            official_requests.lock().unwrap().is_empty(),
            "mapped title must never call official inference"
        );

        // The identical model slug remains official without the title marker.
        body.as_object_mut().unwrap().remove("client_metadata");
        body.as_object_mut().unwrap().remove("type");
        let response = reqwest::Client::new()
            .post(format!("{gateway_url}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.bytes().await.unwrap();
        assert_eq!(official_requests.lock().unwrap().len(), 1);
        assert_eq!(upstream_requests.lock().unwrap().len(), 1);
        let official = official_requests.lock().unwrap()[0].clone();
        assert_eq!(official["tools"], body["tools"]);
        assert_eq!(official["input"], body["input"]);
        assert_eq!(official["text"], body["text"]);
    }
}

#[tokio::test]
async fn omits_unsupported_output_limit_from_official_responses() {
    let (gateway_url, official_requests, _, _codex_home) = spawn_gateway_with_mock_official(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(2),
    )
    .await;
    let mut request = responses_request();
    request["model"] = json!("codex-auto-review");
    request["max_output_tokens"] = json!(8192);

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let official_requests = official_requests.lock().unwrap();
    assert_eq!(official_requests.len(), 1);
    assert!(official_requests[0].get("max_output_tokens").is_none());
}

#[tokio::test]
async fn codex_thread_title_mapping_never_falls_back_when_selected_model_is_missing() {
    let (upstream_url, upstream_requests) = spawn_mock_upstream(MockMode::Text).await;
    let (official_url, official_requests, _, _, _, _) =
        spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let mut config = test_config(upstream_url);
    config.official_responses_url = format!("{official_url}/v1/responses");
    config.providers[0]
        .selected_models
        .push("gpt-missing".to_owned());
    config.providers[0].codex_thread_title_model = Some("gpt-missing".to_owned());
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
    let mut body = responses_request();
    body["model"] = json!("gpt-6-luna");
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header(
            "x-codex-turn-metadata",
            r#"{"turn_trigger":"thread_title"}"#,
        )
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(official_requests.lock().unwrap().is_empty());
    assert!(upstream_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn review_override_routes_http_without_auxiliary_switch() {
    let (upstream_url, upstream_requests) = spawn_mock_upstream(MockMode::Text).await;
    let (official_url, official_requests, _, _, _, _) =
        spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let mut config = test_config(upstream_url);
    config.official_responses_url = format!("{official_url}/v1/responses");
    config.providers[0].auto_review_model = Some("codex-auto-review".to_owned());
    config.providers[0]
        .selected_models
        .push("codex-auto-review".to_owned());
    config.providers[0].cached_models.push(ProviderModel {
        id: "codex-auto-review".to_owned(),
        ..ProviderModel::default()
    });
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
    let mut request = responses_request();
    request["model"] = json!("codex-auto-review");

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        upstream_requests.lock().unwrap()[0]["model"],
        "codex-auto-review"
    );
    assert!(official_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn baidu_review_override_routes_the_selected_model() {
    let (upstream_url, upstream_requests) = spawn_baidu_protocol_upstream().await;
    let mut config = test_config(upstream_url);
    configure_baidu_policy(&mut config);
    configure_custom_headers_from_env(&mut config);
    config.providers[0].model_source = ProviderModelSource::BaiduOneApi;
    let review_model = config.providers[0].selected_models[0].clone();
    config.providers[0].auto_review_model = Some(review_model.clone());
    config.accept_codex_oauth = false;
    assert!(
        config.providers[0]
            .cached_models
            .iter()
            .all(|model| model.id != "codex-auto-review")
    );
    let gateway_url = spawn_gateway_with_config(config).await;
    let mut request = responses_request();
    request["model"] = json!("codex-auto-review");

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let upstream_requests = upstream_requests.lock().unwrap();
    assert_eq!(upstream_requests.len(), 1);
    assert_eq!(upstream_requests[0]["path"], "/v1/messages");
    assert_eq!(upstream_requests[0]["body"]["model"], review_model);
}

#[tokio::test]
async fn custom_only_routes_available_auto_review_model_to_provider() {
    let (upstream_url, upstream_requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.providers[0].cached_models.push(ProviderModel {
        id: "codex-auto-review".to_owned(),
        ..ProviderModel::default()
    });
    let codex_home = tempfile::tempdir().unwrap();
    config.codex_auth_path = codex_home.path().join("auth.json");
    std::fs::write(
        &config.codex_auth_path,
        r#"{"auth_mode":"bedrockApiKey","bedrock_api_key":{"api_key":"codex-mixin-local-test","region":"us-east-1"}}"#,
    )
    .unwrap();
    let gateway_url = spawn_gateway_with_config(config).await;
    let mut request = responses_request();
    request["model"] = json!("codex-auto-review");

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        upstream_requests.lock().unwrap()[0]["model"],
        "codex-auto-review"
    );
}

#[tokio::test]
async fn custom_only_rejects_unavailable_auto_review_model_without_official_auth() {
    let (upstream_url, upstream_requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    let codex_home = tempfile::tempdir().unwrap();
    config.codex_auth_path = codex_home.path().join("auth.json");
    std::fs::write(
        &config.codex_auth_path,
        r#"{"auth_mode":"bedrockApiKey","bedrock_api_key":{"api_key":"codex-mixin-local-test","region":"us-east-1"}}"#,
    )
    .unwrap();
    let gateway_url = spawn_gateway_with_config(config).await;
    let mut request = responses_request();
    request["model"] = json!("codex-auto-review");

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(upstream_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn routes_official_gpt_and_custom_gpt_aliases_separately() {
    let (upstream_url, upstream_requests) = spawn_mock_upstream(MockMode::Text).await;
    let (
        official_url,
        official_requests,
        official_auth_headers,
        official_account_headers,
        _,
        official_forwarded_headers,
    ) = spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let mut config = test_config(upstream_url);
    config.official_responses_url = format!("{official_url}/v1/responses");
    let codex_home = tempfile::tempdir().unwrap();
    let auth_path = codex_home.path().join("auth.json");
    let original_auth =
        r#"{"tokens":{"access_token":"codex-oauth-token","account_id":"account-1"}}"#;
    std::fs::write(&auth_path, original_auth).unwrap();
    config.codex_auth_path = auth_path.clone();
    super::configure_default_official_fixture(&mut config, auth_path);
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    let mut official_request = responses_request();
    official_request["model"] = json!("gpt-5.5");
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("originator", "codex_cli_rs")
        .header("x-codex-originator", "legacy-codex")
        .header("x-openai-subagent", "review")
        .header("x-openai-memgen-request", "true")
        .json(&official_request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(official_requests.lock().unwrap()[0]["model"], "gpt-5.5");
    assert_eq!(
        official_auth_headers.lock().unwrap()[0].as_deref(),
        Some("Bearer codex-oauth-token")
    );
    assert_eq!(
        official_account_headers.lock().unwrap()[0].as_deref(),
        Some("account-1")
    );
    {
        let forwarded_headers = official_forwarded_headers.lock().unwrap();
        assert_eq!(
            forwarded_headers[0]
                .get("originator")
                .and_then(|value| value.to_str().ok()),
            Some("codex_cli_rs")
        );
        assert_eq!(
            forwarded_headers[0]
                .get("x-codex-originator")
                .and_then(|value| value.to_str().ok()),
            Some("legacy-codex")
        );
        assert_eq!(
            forwarded_headers[0]
                .get("x-openai-subagent")
                .and_then(|value| value.to_str().ok()),
            Some("review")
        );
        assert_eq!(
            forwarded_headers[0]
                .get("x-openai-memgen-request")
                .and_then(|value| value.to_str().ok()),
            Some("true")
        );
    }
    assert!(upstream_requests.lock().unwrap().is_empty());

    let mut custom_request = responses_request();
    custom_request["model"] = json!("gpt-5.5-custom");
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("codex-oauth-token")
        .json(&custom_request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(official_requests.lock().unwrap().len(), 1);
    assert_eq!(upstream_requests.lock().unwrap()[0]["model"], "gpt-5.5");
    assert_eq!(
        std::fs::read_to_string(codex_home.path().join("auth.json")).unwrap(),
        original_auth
    );
}

#[tokio::test]
async fn owned_access_only_login_can_send_until_expiry_without_renewing() {
    let (upstream_url, custom) = spawn_mock_upstream(MockMode::Text).await;
    let (official_url, requests, authorization, accounts, _, _) =
        spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("owned.json");
    let token = |exp: i64| {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(json!({"exp": exp}).to_string());
        format!("fixture.{payload}.sig")
    };
    let live = token(chrono::Utc::now().timestamp() + 120);
    let mut login = json!({"tokens":{"account_id":"account-1", "access_token":live}});
    let original = login.to_string();
    std::fs::write(&path, &original).unwrap();
    let mut config = test_config(upstream_url);
    config.official_responses_url = format!("{official_url}/v1/responses");
    config.codex_auth_path = home.path().join("external.json");
    super::configure_default_official_fixture(&mut config, path.clone());
    config.default_openai_provider.as_mut().unwrap().oauth = Some(ProviderOAuthBinding::new(
        OAuthCredentialSource::Account,
        Some("account-1".to_owned()),
    ));
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let mut request = responses_request();
    request["model"] = json!("official:gpt-5.5");
    let send = || {
        client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&request)
            .send()
    };
    assert_eq!(send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        authorization.lock().unwrap()[0],
        Some(format!("Bearer {live}"))
    );
    assert_eq!(accounts.lock().unwrap()[0].as_deref(), Some("account-1"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

    // Replace the fixture with a shorter, expired token so cache invalidation
    // is deterministic even on filesystems with coarse timestamps.
    login["tokens"]["access_token"] = json!(token(1));
    let expired = login.to_string();
    std::fs::write(&path, &expired).unwrap();
    let rejected = send().await.unwrap();
    assert_eq!(rejected.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let rejected: Value = rejected.json().await.unwrap();
    let message = rejected["error"]["message"].as_str().unwrap();
    assert!(message.contains("sign-in is no longer valid"), "{message}");
    assert!(message.contains("internal server error"), "{message}");
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(custom.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expired);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handles_one_hundred_parallel_streams() {
    let (upstream_url, _) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let client = reqwest::Client::new();
    let jobs = (0..100).map(|_| {
        let client = client.clone();
        let url = format!("{gateway_url}/v1/responses");
        async move {
            let response = client
                .post(url)
                .bearer_auth("gateway-key")
                .json(&responses_request())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.text().await.unwrap();
            assert!(body.contains("response.completed"));
        }
    });
    join_all(jobs).await;
}

#[tokio::test]
async fn official_route_never_sends_context_bookkeeping_fields() {
    let database = tempfile::tempdir().unwrap();
    let database_path = database.path().join("context.db");
    let (gateway_url, requests, _, _codex_home) = spawn_gateway_with_mock_official_context(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(30),
        &database_path,
    )
    .await;
    let mut request = responses_request();
    request["model"] = json!("gpt-5.5");
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("thread-id", "official-bookkeeping")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1, "one round: {recorded:?}");
    let sent = recorded[0].to_string();
    assert!(
        !sent.contains("__mixin_internal"),
        "internal bookkeeping reached the official backend: {sent}"
    );
    let instructions = recorded[0]["instructions"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        instructions.contains("<context_management>"),
        "context guidance must still reach the model: {instructions}"
    );
}

#[tokio::test]
async fn official_workspace_conflict_blocks_dispatch_until_the_right_login_returns() {
    let (upstream_url, custom) = spawn_mock_upstream(MockMode::Text).await;
    let (official_url, requests, authorization, accounts, _, _) =
        spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("auth.json");
    let token = |workspace: &str| {
        let claims = json!({
            "exp": 4_102_444_800i64,
            "https://api.openai.com/auth": { "chatgpt_account_id": workspace }
        });
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("fixture.{payload}.sig")
    };
    let wrong = token("other-workspace");
    let right = token("account-1");
    let mut login = json!({"tokens": {
        "account_id": "account-1",
        "id_token": right,
        "access_token": wrong,
    }});
    let original = login.to_string();
    std::fs::write(&path, &original).unwrap();
    let mut config = test_config(upstream_url);
    config.official_responses_url = format!("{official_url}/v1/responses");
    config.codex_auth_path = path.clone();
    super::configure_default_official_fixture(&mut config, path.clone());
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let mut request = responses_request();
    request["model"] = json!("official:gpt-5.5");
    let send = || {
        client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&request)
            .send()
    };
    let rejected = send().await.unwrap();
    assert_eq!(rejected.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error = rejected.text().await.unwrap();
    for private in [
        wrong.as_str(),
        right.as_str(),
        "other-workspace",
        "account-1",
    ] {
        assert!(!error.contains(private));
    }
    assert!(requests.lock().unwrap().is_empty());
    assert!(authorization.lock().unwrap().is_empty());
    assert!(custom.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

    // Keep the same gateway and binding. A corrected login can immediately
    // serve the original model without adopting the other workspace.
    login["tokens"]["access_token"] = json!(right);
    let corrected = login.to_string();
    std::fs::write(&path, &corrected).unwrap();
    assert_eq!(send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(accounts.lock().unwrap()[0].as_deref(), Some("account-1"));
    assert_eq!(
        authorization.lock().unwrap()[0],
        Some(format!("Bearer {right}"))
    );
    assert!(custom.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), corrected);
}

#[tokio::test]
async fn inbound_codex_auth_tracks_token_rotation_and_bare_model_requires_primary() {
    let (upstream_url, _) = spawn_mock_upstream(MockMode::Text).await;
    let (official_url, _, auth_headers, account_headers, _, _) =
        spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;

    let temp = tempfile::tempdir().unwrap();
    let codex_auth = temp.path().join("codex-auth.json");
    std::fs::write(
        &codex_auth,
        r#"{"tokens":{"access_token":"codex-token-v1","account_id":"acct-b"}}"#,
    )
    .unwrap();
    let owned_account_auth = temp.path().join("gpt-pro.json");
    std::fs::write(
        &owned_account_auth,
        r#"{"tokens":{"access_token":"owned-pro-token","account_id":"acct-b"}}"#,
    )
    .unwrap();

    // Case 1: Named `gpt-pro` exists, but Codex is signed out (no primary):
    // bare `gpt-5.4` must fail explicitly without silently spending `gpt-pro`.
    let mut no_primary_config = test_config(upstream_url.clone());
    no_primary_config.official_responses_url = format!("{official_url}/v1/responses");
    no_primary_config.codex_auth_path = codex_auth.clone();
    no_primary_config.default_openai_provider = None;
    no_primary_config.default_openai_auth_path = None;
    let no_primary_url = spawn_gateway_with_config(no_primary_config).await;
    let client = reqwest::Client::new();
    let mut bare_req = responses_request();
    bare_req["model"] = json!("gpt-5.4");
    let bare_res = client
        .post(format!("{no_primary_url}/v1/responses"))
        .bearer_auth("codex-token-v1")
        .json(&bare_req)
        .send()
        .await
        .unwrap();
    assert_eq!(bare_res.status(), StatusCode::BAD_REQUEST);

    // Case 2: `gpt-pro` is passively marked as primary (present in both
    // `providers` and `default_openai_provider`) and Codex rotates its inbound
    // token inside the 30-second cache window.
    let mut primary_config = test_config(upstream_url);
    primary_config.official_responses_url = format!("{official_url}/v1/responses");
    primary_config.codex_auth_path = codex_auth.clone();
    let mut gpt_pro = codex_mixin::provider::ProviderPreset::OpenAi.create("gpt-pro", "GPT Pro");
    gpt_pro.base_url = official_url.clone();
    gpt_pro.oauth = Some(codex_mixin::provider::ProviderOAuthBinding::new(
        codex_mixin::provider::OAuthCredentialSource::Account,
        Some("acct-b".to_owned()),
    ));
    gpt_pro.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: "gpt-5.4".to_owned(),
        ..Default::default()
    }];
    gpt_pro.selected_models = vec!["gpt-5.4".to_owned()];
    primary_config.providers.push(gpt_pro.clone());
    primary_config.default_openai_provider = Some(gpt_pro);
    primary_config.default_openai_auth_path = Some(owned_account_auth);

    let gateway_url = spawn_gateway_with_config(primary_config).await;
    // Prime inbound cache with v1 token.
    let res1 = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("codex-token-v1")
        .json(&bare_req)
        .send()
        .await
        .unwrap();
    assert_eq!(res1.status(), StatusCode::OK);

    // Rotate codex auth token to v2 immediately (within the 30s cache window).
    std::fs::write(
        &codex_auth,
        r#"{"tokens":{"access_token":"codex-token-v2","account_id":"acct-b"}}"#,
    )
    .unwrap();
    let res2 = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("codex-token-v2")
        .json(&bare_req)
        .send()
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::OK);

    // Outbound used `gpt-pro`'s own independent credential, not Codex's token.
    let sent_auth = auth_headers.lock().unwrap().clone();
    assert_eq!(
        sent_auth,
        vec![
            Some("Bearer owned-pro-token".to_owned()),
            Some("Bearer owned-pro-token".to_owned()),
        ]
    );
    let sent_accounts = account_headers.lock().unwrap().clone();
    assert_eq!(
        sent_accounts,
        vec![Some("acct-b".to_owned()), Some("acct-b".to_owned())]
    );
}
