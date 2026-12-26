use super::*;

async fn request_messages_model(gateway: &str, model: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({"model":model,"max_tokens":80,"stream":true,"messages":[{"role":"user","content":"hello"}]}))
        .send().await.unwrap()
}

#[tokio::test]
async fn native_messages_accepts_a_unique_selected_model_without_a_provider_suffix() {
    for mode in [ModelSelectionMode::Selected, ModelSelectionMode::All] {
        let (url, requests) = spawn_mock_upstream(MockMode::Text).await;
        let mut config = test_config(url);
        let mut other = config.providers[0].clone();
        other.id = "other".to_owned();
        other.selected_models = vec!["panel-a".to_owned()];
        config.providers.push(other);
        config.providers[0].model_selection = mode;
        if mode == ModelSelectionMode::All {
            config.providers[0].selected_models.clear();
        }
        let gateway = spawn_gateway_with_config(config).await;
        for model in [
            "DeepSeek-V4-Flash",
            "deepseek-v4-flash",
            "DeepSeek-V4-Flash-custom",
        ] {
            let response = request_messages_model(&gateway, model).await;
            assert_eq!(response.status(), StatusCode::OK, "{mode:?} {model}");
            assert!(response.text().await.unwrap().contains("message_stop"));
        }
        let mut body = responses_request();
        body["model"] = json!("DeepSeek-V4-Flash");
        let response = reqwest::Client::new()
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|r| r["model"] == "DeepSeek-V4-Flash"));
    }
}

#[tokio::test]
async fn native_messages_never_picks_an_ambiguous_hidden_or_reserved_target() {
    let (url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(url);
    config.providers[0].selected_models = vec!["panel-a".to_owned()];
    let mut other = config.providers[0].clone();
    other.id = "other".to_owned();
    other.cached_models.push(ProviderModel {
        id: "DeepSeek-V4-Flash-custom".to_owned(),
        ..Default::default()
    });
    other.model_selection = ModelSelectionMode::All;
    other.selected_models.clear();
    config.providers.push(other);
    let gateway = spawn_gateway_with_config(config).await;
    for model in [
        "panel-a",
        "PANEL-A",
        "DeepSeek-V4-Flash-custom",
        "deepseek-v4-flash-custom",
        "gpt-5.5",
        "auto/missing",
        "unknown",
    ] {
        let response = request_messages_model(&gateway, model).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{model}");
    }
    assert!(requests.lock().unwrap().is_empty());
    let response = request_messages_model(&gateway, "panel-a-other").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.text().await.unwrap().contains("message_stop"));
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn native_messages_never_reinterprets_a_desktop_catalog_id() {
    let (url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(url);
    config.gateway_client_keys.claude_desktop = Some("desktop-key".to_owned());
    let gateway = spawn_gateway_with_config(config).await;
    for (id, expected) in [
        ("panel-a", StatusCode::BAD_REQUEST),
        ("panel-a-custom", StatusCode::OK),
    ] {
        let route = codex_mixin::clients::claude_desktop::route_id(id);
        let response = reqwest::Client::new()
            .post(format!("{gateway}/claude-desktop/v1/messages"))
            .bearer_auth("desktop-key")
            .json(&json!({"model":route,"max_tokens":80,"stream":true,"messages":[{"role":"user","content":"hello"}]}))
            .send().await.unwrap();
        assert_eq!(response.status(), expected, "{id}");
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["model"], "panel-a");
}

#[tokio::test]
async fn native_messages_implicit_review_uses_the_only_selected_provider_in_either_order() {
    for reverse in [false, true] {
        let (cached_url, cached) = spawn_mock_upstream(MockMode::Text).await;
        let (all_url, selected) = spawn_mock_upstream(MockMode::Text).await;
        let mut config = test_config(cached_url);
        config.providers[0].cached_models.push(ProviderModel {
            id: "codex-auto-review".to_owned(),
            ..Default::default()
        });
        config.providers[0].model_selection = ModelSelectionMode::Selected;
        config.providers[0].selected_models = vec!["panel-a".to_owned()];
        let mut all = config.providers[0].clone();
        all.id = "all".to_owned();
        all.base_url = all_url;
        all.model_selection = ModelSelectionMode::All;
        all.selected_models.clear();
        config.providers.push(all);
        if reverse {
            config.providers.reverse();
        }
        let gateway = spawn_gateway_with_config(config).await;
        for model in ["codex-auto-review", "deepseek-v4-flash"] {
            let body = json!({"model":model,"messages":[{"role":"user","content":"abcd"}]});
            assert_eq!(estimated_message_tokens(&gateway, &body).await, 5);
        }
        assert!(cached.lock().unwrap().is_empty());
        assert!(selected.lock().unwrap().is_empty());
        let response = request_messages_model(&gateway, "codex-auto-review").await;
        assert_eq!(response.status(), StatusCode::OK, "reverse={reverse}");
        assert!(response.text().await.unwrap().contains("message_stop"));
        assert!(cached.lock().unwrap().is_empty());
        let requests = selected.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["model"], "codex-auto-review");
    }
}

#[tokio::test]
async fn native_messages_rejects_ambiguous_implicit_review_models() {
    let (url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(url);
    config.providers[0].cached_models.push(ProviderModel {
        id: "codex-auto-review".to_owned(),
        ..Default::default()
    });
    config.providers[0].selected_models = vec!["codex-auto-review".to_owned()];
    let mut other = config.providers[0].clone();
    other.id = "other".to_owned();
    config.providers.push(other);
    let gateway = spawn_gateway_with_config(config).await;
    let response = request_messages_model(&gateway, "codex-auto-review").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn native_messages_rejects_a_delisted_review_mapping_without_a_fallback() {
    let (url, pinned) = spawn_mock_upstream(MockMode::Text).await;
    let (other_url, other_requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(url);
    let mut other = config.providers[0].clone();
    config.providers[0].auto_review_model = Some("review-x".to_owned());
    config.providers[0]
        .selected_models
        .push("review-x".to_owned());
    other.id = "other".to_owned();
    other.base_url = other_url;
    other.cached_models.push(ProviderModel {
        id: "codex-auto-review".to_owned(),
        ..Default::default()
    });
    other.model_selection = ModelSelectionMode::All;
    other.selected_models.clear();
    config.providers.push(other);
    let gateway = spawn_gateway_with_config(config).await;
    let response = request_messages_model(&gateway, "codex-auto-review").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("configured Codex review model is unavailable")
    );
    assert!(pinned.lock().unwrap().is_empty());
    assert!(other_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn native_messages_honors_the_configured_review_mapping_over_a_bare_alias() {
    let (url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(url);
    let mut other = config.providers[0].clone();
    config.providers[0].auto_review_model = Some("panel-a".to_owned());
    other.id = "other".to_owned();
    other.cached_models.push(ProviderModel {
        id: "codex-auto-review".to_owned(),
        ..Default::default()
    });
    other.model_selection = ModelSelectionMode::All;
    other.selected_models.clear();
    config.providers.push(other);
    let gateway = spawn_gateway_with_config(config).await;
    let response = request_messages_model(&gateway, "codex-auto-review").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.text().await.unwrap().contains("message_stop"));
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["model"], "panel-a");
}

#[tokio::test]
async fn anthropic_messages_ignores_legacy_model_level_endpoint() {
    let hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let hits2 = Arc::clone(&hits);
    let upstream = Router::new().route(
        "/{*path}",
        // Read the request body before replying. Windows resets a socket that
        // closes with unread data, and the gateway then sees a send error.
        post(move |uri: OriginalUri, _body: bytes::Bytes| async move {
            hits2.lock().unwrap().push(uri.path().to_owned());
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(text_sse()))
                .unwrap()
        }),
    );
    let upstream_url = spawn_router(upstream).await;
    let mut config = test_config(upstream_url);
    config.providers[0].cached_models[0].api_path =
        Some("/v1/models/deepseek-v4/messages".to_owned());
    config.providers[0].selected_models = vec!["DeepSeek-V4-Flash".to_owned()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&responses_request())
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "gateway response: {body}");
    assert!(body.contains("response.completed"));
    let hits = hits.lock().unwrap();
    assert_eq!(hits.as_slice(), ["/v1/messages"]);
}

#[tokio::test]
async fn native_messages_runs_context_tools_with_session() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextStatusThenText).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "native-context")
        .header("anthropic-beta", "context-1m-2025-08-07")
        .json(&json!({"model":"DeepSeek-V4-Flash-custom","max_tokens":1024,"stream":true,"messages":[{"role":"user","content":"hello"}]}))
        .send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("hello") && text.contains(" codex"), "{text}");
    assert!(!text.contains("mixin_context"), "{text}");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]["tools"]
            .to_string()
            .contains("mixin_context_status")
    );
    assert_eq!(requests[0]["__anthropic_beta"], "context-1m-2025-08-07");
}

#[tokio::test]
async fn native_messages_compression_keeps_summary_without_original_metadata() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::ContextCompressThenText).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    config.context.protected_messages = 1;
    config.context.protected_tokens = 1;
    let database = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let body = json!({"model":"DeepSeek-V4-Flash-custom","max_tokens":1024,"stream":true,
    "system":[{"type":"text","text":"rules","cache_control":{"type":"ephemeral"}}],
    "messages":[
        {"role":"user","content":"dev rules"},
        {"role":"user","content":"explore two ideas"},
        {"role":"assistant","content":[{"type":"text","text":format!("alpha {}", "word ".repeat(400)),"cache_control":{"type":"ephemeral"}}]},
        {"role":"assistant","content":[{"type":"text","text":format!("beta {}", "word ".repeat(400)),"cache_control":{"type":"ephemeral"}}]},
        {"role":"user","content":"continue"}
    ]});
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "native-compress")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(
        text.contains("hello") && !text.contains("mixin_context"),
        "{text}"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["system"][0], body["system"][0]);
    let blocks: Vec<_> = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
        .collect();
    let summary = blocks
        .iter()
        .find(|block| {
            block["text"]
                .as_str()
                .is_some_and(|text| text.contains("<context_summary"))
        })
        .unwrap();
    assert!(
        summary["text"]
            .as_str()
            .unwrap()
            .contains("alpha and beta explored two ideas")
    );
    assert!(summary.get("cache_control").is_none());
    assert!(!requests[1]["messages"].to_string().contains("alpha word"));
}

#[tokio::test]
async fn native_messages_preserves_thinking_and_options_with_context() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Thinking).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let body = json!({
        "model":"DeepSeek-V4-Flash-custom", "max_tokens":2048, "stream":false,
        "system":[{"type":"text","text":"rules","cache_control":{"type":"ephemeral"}}],
        "thinking":{"type":"enabled","budget_tokens":1024}, "output_config":{"effort":"high"},
        "metadata":{"user_id":"person"},
        "temperature":0.5, "stop_sequences":["STOP"],
        "tools":[{"name":"tool.with.punctuation","description":"test","input_schema":{"type":"object"},"cache_control":{"type":"ephemeral"}}],
        "messages":[
            {"role":"user","content":[{"type":"text","text":"hello","cache_control":{"type":"ephemeral"}}]},
            {"role":"assistant","content":[{"type":"thinking","thinking":"signed","signature":"sig"},{"type":"thinking","thinking":"unsigned"},{"type":"redacted_thinking","data":"opaque"},{"type":"tool_use","id":"call_1","name":"tool.with.punctuation","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"failed","is_error":true}]}
        ]
    });
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "native-thinking")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result: Value = response.json().await.unwrap();
    assert_eq!(
        result["content"][0],
        json!({"type":"thinking","thinking":"checked constraints","signature":"signed-state"})
    );
    assert_eq!(
        result["usage"],
        json!({"input_tokens":10,"output_tokens":8})
    );
    assert_eq!(result["stop_reason"], "end_turn");
    let captured = requests.lock().unwrap();
    let sent = &captured[0];
    assert_eq!(sent["system"][0], body["system"][0]);
    assert_eq!(sent["thinking"], body["thinking"]);
    assert_eq!(sent["output_config"], body["output_config"]);
    assert_eq!(sent["metadata"], body["metadata"]);
    assert_eq!(sent["temperature"], 0.5);
    assert_eq!(sent["stop_sequences"], json!(["STOP"]));
    assert_eq!(sent["tools"][0], body["tools"][0]);
    let blocks: Vec<_> = sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
        .collect();
    for expected in body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
    {
        assert!(blocks.contains(&expected), "missing {expected}: {blocks:?}");
    }
    assert!(!sent.to_string().contains("__mixin_native_block"));
}

#[tokio::test]
async fn native_messages_relay_preserves_complete_frames_and_rejects_partial_tails() {
    let prefix = concat!(
        ": native keepalive\r\n\r\n",
        "event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\r\n\r\n",
        "event: content_block_delta\r\nid: 77\r\ndata: {\"type\":\"content_block_delta\",\r\n",
        "data: \"delta\":{\"type\":\"text_delta\",\"text\":\"visible\"}}\r\n\r\n"
    );
    let named_stop = "event: message_stop\r\ndata: {}\r\n\r\n";
    let cr_stop = "event: message_stop\rdata: {\"type\":\"message_stop\"}\r\r";
    let data_stop = "data: {\"type\":\"message_stop\"}\n\n";
    let native_error = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"provider interrupted\"}}\n\n";
    for (tail, expected) in [
        (named_stop, Some(named_stop)),
        (cr_stop, Some(cr_stop)),
        (data_stop, Some(data_stop)),
        (native_error, Some(native_error)),
        ("", None),
        ("event: message_delta\n", None),
        ("event: message_delta\ndata: {\"type\":\"message_", None),
        ("data: {broken\n\n", None),
        ("data: [DONE]\n\n", None),
    ] {
        let wire = format!("{prefix}{tail}");
        let upstream = Router::new().route(
            "/v1/messages",
            post(move |_body: bytes::Bytes| {
                let wire = wire.clone();
                async move { ([(header::CONTENT_TYPE, "text/event-stream")], wire) }
            }),
        );
        let gateway = spawn_gateway(spawn_router(upstream).await).await;
        let reply = request_native_stream(&gateway, "DeepSeek-V4-Flash-custom").await;
        let text = reply.text().await.unwrap();
        if let Some(end) = expected {
            assert_eq!(text, format!("{prefix}{end}"));
        } else {
            let error = text.strip_prefix(prefix).unwrap();
            assert!(error.starts_with("event: error\n"), "{text}");
            let mut rest = error.as_bytes().to_vec();
            let events = drain_events(&mut rest);
            assert!(rest.is_empty());
            assert_eq!(events.len(), 1);
            let payload: Value = serde_json::from_str(&events[0].data).unwrap();
            assert_eq!(payload["type"], "error");
            assert_eq!(payload["error"]["type"], "api_error");
        }
    }
}

async fn request_native_stream(gateway: &str, model: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({"model":model,"max_tokens":128,"stream":true,"messages":[{"role":"user","content":"hello"}]}))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
}

#[tokio::test]
async fn native_messages_keeps_split_utf8_and_mixed_line_endings_byte_exact() {
    let start = "\u{feff}: keepalive\r\n\r\n";
    let text = "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"\u{82b1}\"}}\r\n\r\n";
    let stop = "event: message_stop\rdata: {\"type\":\"message_stop\"}\r\r\n";
    let wire = format!("{start}{text}{stop}").into_bytes();
    let split = start.len() + text.find('\u{82b1}').unwrap() + 1;
    let payload = bytes::Bytes::copy_from_slice(&wire);
    let release = Arc::new(tokio::sync::Notify::new());
    let signal = release.clone();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |_body: bytes::Bytes| {
            let signal = signal.clone();
            let payload = payload.clone();
            async move {
                let stream = async_stream::stream! {
                    yield Ok::<_, std::convert::Infallible>(payload.slice(..split));
                    signal.notified().await;
                    yield Ok(payload.slice(split..payload.len()-1));
                    signal.notified().await;
                    yield Ok(payload.slice(payload.len()-1..));
                };
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from_stream(stream),
                )
            }
        }),
    );
    let gateway = spawn_gateway(spawn_router(upstream).await).await;
    let mut response = request_native_stream(&gateway, "DeepSeek-V4-Flash-custom").await;
    let mut received = Vec::new();
    for len in [start.len(), start.len() + text.len()] {
        while received.len() < len {
            received.extend_from_slice(&response.chunk().await.unwrap().unwrap());
        }
        release.notify_one();
        assert_eq!(received.as_slice(), &wire[..len]);
    }
    received.extend_from_slice(&response.bytes().await.unwrap());
    assert_eq!(received, wire);
}

#[tokio::test]
async fn native_messages_preserves_the_bom_on_a_data_only_error_once() {
    let wire = "\u{feff}data: {\"type\":\"error\",\"error\":{\"message\":\"stopped\"}}\r\n\r\n";
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |_body: bytes::Bytes| async move {
            ([(header::CONTENT_TYPE, "text/event-stream")], wire)
        }),
    );
    let gateway = spawn_gateway(spawn_router(upstream).await).await;
    let reply = request_native_stream(&gateway, "DeepSeek-V4-Flash-custom").await;
    assert_eq!(reply.bytes().await.unwrap().as_ref(), wire.as_bytes());
}

#[tokio::test]
async fn native_messages_does_not_forward_half_a_frame_on_a_transport_error() {
    let partial = "event: content_block_delta\ndata: {\"delta\":";
    let tail = native_messages_reset_after(partial, "failed").await;
    assert!(tail.starts_with("event: error\n"), "{tail}");
    assert_eq!(tail.matches("event: error").count(), 1);
    assert!(
        !tail.contains("127.0.0.1") && !tail.contains("http://"),
        "{tail}"
    );
    let stop = "data: {\"type\":\"message_stop\"}\r\r";
    assert_eq!(native_messages_reset_after(stop, "completed").await, stop);
}

async fn native_messages_reset_after(last: &'static str, expected_status: &str) -> String {
    let prefix =
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n";
    let release = Arc::new(tokio::sync::Notify::new());
    let signal = release.clone();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |_body: bytes::Bytes| {
            let signal = signal.clone();
            async move {
                let stream = async_stream::stream! {
                    yield Ok::<_, std::io::Error>(format!("{prefix}{last}"));
                    signal.notified().await;
                    yield Err(std::io::Error::other("synthetic reset"));
                };
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from_stream(stream),
                )
            }
        }),
    );
    let mut config = test_config(spawn_router(upstream).await);
    let provider = format!("relay-{}", uuid::Uuid::new_v4().simple());
    config.providers[0].id = provider.clone();
    let gateway = spawn_gateway_with_config(config).await;
    let mut response =
        request_native_stream(&gateway, &format!("DeepSeek-V4-Flash-{provider}")).await;
    let mut received = Vec::new();
    while received.len() < prefix.len() {
        received.extend_from_slice(&response.chunk().await.unwrap().unwrap());
    }
    release.notify_one();
    assert_eq!(received, prefix.as_bytes());
    let tail = response.text().await.unwrap();
    assert_native_relay_turn(&gateway, &provider, expected_status).await;
    tail
}

#[tokio::test]
async fn native_messages_rejects_invalid_bytes_before_observing_a_later_stop() {
    let prefix = b": keepalive\n\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n";
    let stop = b"data: {\"type\":\"message_stop\",\"usage\":{\"input_tokens\":99}}\n\n";
    for malformed in [
        &b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"\xff\"}}\n\n"[..],
        b"event: content_block_delta\ndata:\n\n",
        b"event: content_block_delta\ndata\n\n",
        b"data: {broken\n\n",
        b"data: null\n\n",
    ] {
        let wire = [prefix.as_slice(), malformed, stop.as_slice()].concat();
        let hits = Arc::new(AtomicUsize::new(0));
        let calls = hits.clone();
        let upstream = Router::new().route(
            "/v1/messages",
            post(move |_body: bytes::Bytes| {
                calls.fetch_add(1, Ordering::SeqCst);
                let wire = wire.clone();
                async move { ([(header::CONTENT_TYPE, "text/event-stream")], wire) }
            }),
        );
        let mut config = test_config(spawn_router(upstream).await);
        let provider = format!("relay-{}", uuid::Uuid::new_v4().simple());
        config.providers[0].id = provider.clone();
        let gateway = spawn_gateway_with_config(config).await;
        let reply = request_native_stream(&gateway, &format!("DeepSeek-V4-Flash-{provider}")).await;
        let bytes = reply.bytes().await.unwrap();
        let tail = bytes.strip_prefix(prefix.as_slice()).unwrap();
        let error = std::str::from_utf8(tail).unwrap();
        let data = error.strip_prefix("event: error\ndata: ").unwrap().strip_suffix("\n\n").unwrap();
        let payload: Value = serde_json::from_str(data).unwrap();
        assert_eq!(payload, json!({"type":"error","error":{
            "type":"api_error","message":"invalid upstream Messages event"
        }}));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_native_relay_turn(&gateway, &provider, "failed").await;
    }
}

async fn assert_native_relay_turn(gateway: &str, provider: &str, expected_status: &str) {
    let client = reqwest::Client::new();
    let turns = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let turns = client
                .get(format!("{gateway}/v1/usage/turns?provider={provider}"))
                .bearer_auth("gateway-key")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Vec<Value>>()
                .await
                .unwrap();
            if !turns.is_empty() {
                break turns;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["status"], expected_status);
    assert_eq!(turns[0]["input_tokens"], 7);
}

#[tokio::test]
async fn native_messages_preserves_streaming_thinking_and_usage() {
    let (upstream_url, _) = spawn_mock_upstream(MockMode::Thinking).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let response = reqwest::Client::new().post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key").header("x-session-id", "native-stream")
        .json(&json!({"model":"DeepSeek-V4-Flash-custom","max_tokens":1024,"stream":true,"messages":[{"role":"user","content":"hello"}]})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(
        text.contains("thinking_delta") && text.contains("checked constraints"),
        "{text}"
    );
    assert!(
        text.contains("signature_delta") && text.contains("signed-state"),
        "{text}"
    );
    assert!(
        text.contains("\"input_tokens\":10") && text.contains("\"output_tokens\":8"),
        "{text}"
    );
}

#[tokio::test]
async fn native_messages_thinking_normalization_preserves_block_metadata() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let first = json!({"type":"thinking","thinking":"first","signature":"first-signature"});
    let last = json!({"type":"thinking","thinking":"last","signature":"last-signature"});
    let redacted = json!({"type":"redacted_thinking","data":"opaque"});
    let unsigned = json!({"type":"thinking","thinking":"unsigned"});
    let text = json!({"type":"text","text":"before compress","cache_control":{"type":"ephemeral"}});
    let tool = json!({"type":"tool_use","id":"client-call","name":"tool.with.punctuation","input":{"key":"value"}});
    let response = reqwest::Client::new().post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key").header("x-session-id", "native-normalization")
        .json(&json!({
            "model":"DeepSeek-V4-Flash-custom", "max_tokens":1024, "stream":true,
            "messages":[
                {"role":"user","content":"start"},
                {"role":"assistant","content":[first, text, last, redacted, unsigned, tool]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"client-call","content":"done"}]}
            ],
            "tools":[{"name":"tool.with.punctuation","description":"test tool","input_schema":{"type":"object"}}]
        })).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.text().await.unwrap();
    assert!(stream.contains("message_stop"), "{stream}");
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 1);
    let assistant = captured[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    assert_eq!(
        assistant["content"],
        json!([first, last, redacted, unsigned, text, tool])
    );
    assert!(!captured[0].to_string().contains("__mixin_native_block"));
}

#[tokio::test]
async fn native_messages_bypasses_context_when_disabled_and_derives_a_session_when_enabled() {
    for enabled in [false, true] {
        let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
        let mut config = test_config(upstream_url);
        config.context.enabled = enabled;
        let database = tempfile::tempdir().unwrap();
        let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
        let client = reqwest::Client::new();
        let mut request = client.post(format!("{gateway}/v1/messages")).bearer_auth("gateway-key")
            .json(&json!({"model":"DeepSeek-V4-Flash-custom","max_tokens":1024,"stream":true,"messages":[{"role":"user","content":"hello"}]}));
        if !enabled {
            request = request.header("x-session-id", "disabled");
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.text().await.unwrap();
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        // Without a session header the gateway derives one from the first user
        // message, so an enabled engine manages the request too.
        assert_eq!(captured[0].to_string().contains("mixin_context"), enabled);
    }
}

#[tokio::test]
async fn native_messages_keeps_sessions_isolated() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    for (session, message) in [
        ("native-alpha", "private alpha"),
        ("native-beta", "private beta"),
    ] {
        let response = reqwest::Client::new().post(format!("{gateway}/v1/messages"))
            .bearer_auth("gateway-key").header("x-session-id", session)
            .json(&json!({"model":"DeepSeek-V4-Flash-custom","max_tokens":1024,"stream":true,"messages":[{"role":"user","content":message}]})).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.text().await.unwrap();
    }
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert!(
        captured[0]["messages"]
            .to_string()
            .contains("private alpha")
    );
    assert!(
        !captured[1]["messages"]
            .to_string()
            .contains("private alpha")
    );
    assert!(captured[1]["messages"].to_string().contains("private beta"));
}

fn messages_image_block() -> Value {
    // A tiny deterministic noisy PNG makes the JPEG smaller without a large fixture.
    let mut seed = 17_u32;
    let pixels = image::RgbImage::from_fn(64, 48, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [r, g, b, _] = seed.to_be_bytes();
        image::Rgb([r, g, b])
    });
    let mut png = std::io::Cursor::new(Vec::new());
    pixels.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let data = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
    json!({
        "type":"image", "source":{"type":"base64","media_type":"image/png","data":data}
    })
}

#[tokio::test]
async fn native_messages_only_compresses_image_content_on_first_send_and_replay() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway(upstream).await;
    let client = reqwest::Client::new();
    let image = messages_image_block();
    let input = json!({"attachment":image});
    let schema = json!({
        "type":"object", "properties":{"attachment":{"type":"object","examples":[image]}}
    });
    let body = json!({
        "model":"DeepSeek-V4-Flash-custom", "max_tokens":256, "stream":true,
        "tools":[{"name":"save_attachment","input_schema":schema}],
        "messages":[
            {"role":"user","content":[{"type":"text","text":"save this"},image]},
            {"role":"assistant","content":[
                {"type":"tool_use","name":"save_attachment","id":"save_1","input":input}
            ]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"save_1","content":"saved"}]}
        ]
    });
    for _ in 0..2 {
        let response = client
            .post(format!("{gateway}/v1/messages"))
            .bearer_auth("gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.text().await.unwrap().contains("message_stop"));
    }

    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    for sent in captured.iter() {
        assert_eq!(sent["tools"][0]["input_schema"], schema);
        assert_eq!(sent["messages"][1]["content"][0]["input"], input);
        let source = &sent["messages"][0]["content"][1]["source"];
        assert_eq!(source["media_type"], "image/jpeg");
        assert_eq!(
            base64_png_dimensions(source["data"].as_str().unwrap()),
            (64, 48)
        );
    }
    assert_eq!(captured[0]["messages"], captured[1]["messages"]);
}

#[tokio::test]
async fn native_web_fetch_document_image_survives_payload_retry_and_replay() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let captured = Arc::clone(&captured);
            async move {
                let mut requests = captured.lock().unwrap();
                requests.push(body);
                if requests.len() == 1 {
                    return (StatusCode::PAYLOAD_TOO_LARGE, "too large").into_response();
                }
                ([(header::CONTENT_TYPE, "text/event-stream")], text_sse()).into_response()
            }
        }),
    ))
    .await;
    let gateway = spawn_gateway(upstream).await;
    let client = reqwest::Client::new();
    let image = messages_image_block();
    let url = "https://example.invalid/guide";
    let input = json!({"attachment":image});
    let body = json!({
        "model":"DeepSeek-V4-Flash-custom","max_tokens":256,"stream":true,
        "tools":[
            {"type":"web_fetch_20250910","name":"web_fetch"},
            {"name":"save_attachment","input_schema":{"type":"object","examples":[input]}}
        ],
        "messages":[
            {"role":"user","content":"save the diagram"},
            {"role":"assistant","content":[
                {"type":"server_tool_use","id":"srvtoolu_1","name":"web_fetch","input":{"url":url}},
                {"type":"web_fetch_tool_result","tool_use_id":"srvtoolu_1","content":{
                    "type":"web_fetch_result","url":url,"content":{
                        "type":"document","title":"guide","source":{
                            "type":"content","content":[{"type":"text","text":"diagram"},image]
                        }
                    }
                }},
                {"type":"tool_use","id":"save_1","name":"save_attachment","input":input}
            ]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"save_1","content":"saved"}]}
        ]
    });
    for _ in 0..2 {
        let response = client
            .post(format!("{gateway}/v1/messages"))
            .bearer_auth("gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.text().await.unwrap().contains("message_stop"));
    }
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 3);
    let path = "/messages/1/content/1/content/content/source/content/1/source";
    for sent in captured.iter() {
        let source = sent.pointer(path).unwrap();
        assert_eq!(source["media_type"], "image/jpeg");
        assert_eq!(
            base64_png_dimensions(source["data"].as_str().unwrap()),
            (64, 48)
        );
        assert_eq!(sent["messages"][1]["content"][2]["input"], input);
        assert_eq!(sent["tools"], body["tools"]);
    }
    let first = captured[0].pointer(path).unwrap()["data"].as_str().unwrap();
    let retry = captured[1].pointer(path).unwrap()["data"].as_str().unwrap();
    assert!(retry.len() < first.len());
    assert_eq!(captured[0]["messages"], captured[2]["messages"]);
}

#[tokio::test]
async fn native_messages_does_not_retry_a_413_for_an_image_in_a_schema() {
    let (upstream, requests) =
        spawn_compression_upstream(false, Some(StatusCode::PAYLOAD_TOO_LARGE)).await;
    let gateway = spawn_gateway(upstream).await;
    let schema = json!({"type":"object", "examples":[messages_image_block()]});
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model":"DeepSeek-V4-Flash-custom", "max_tokens":256, "stream":true,
            "tools":[{"name":"save_attachment","input_schema":schema}],
            "messages":[{"role":"user","content":"what formats can I save?"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0]["body"]["tools"][0]["input_schema"], schema);
}

#[tokio::test]
async fn native_messages_context_retries_image_413() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let captured = Arc::clone(&captured);
            async move {
                let first = {
                    let mut requests = captured.lock().unwrap();
                    requests.push(body);
                    requests.len() == 1
                };
                if first {
                    return Response::builder()
                        .status(StatusCode::PAYLOAD_TOO_LARGE)
                        .body(Body::from("too large"))
                        .unwrap();
                }
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(text_sse()))
                    .unwrap()
            }
        }),
    ))
    .await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let image_url = png_data_url(3000, 1500);
    let data = image_url.split_once(";base64,").unwrap().1;
    let response = reqwest::Client::new().post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key").header("x-session-id", "native-413")
        .json(&json!({"model":"DeepSeek-V4-Flash-custom","max_tokens":1024,"stream":true,"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":data}}]}]})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let source = &requests[1]["messages"][0]["content"][0]["source"];
    assert_eq!(source["media_type"], "image/jpeg");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(source["data"].as_str().unwrap())
        .unwrap();
    let image = image::load_from_memory(&decoded).unwrap();
    assert_eq!((image.width(), image.height()), (768, 384));
}

#[tokio::test]
async fn native_messages_hosted_tools_remain_passthrough() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let captured = Arc::clone(&captured);
            async move {
                captured.lock().unwrap().push(body);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(web_search_sse()))
                    .unwrap()
            }
        }),
    ))
    .await;
    let mut config = test_config(upstream);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let response = reqwest::Client::new().post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key").header("x-session-id", "native-hosted")
        .json(&json!({"model":"DeepSeek-V4-Flash-custom","max_tokens":1024,"stream":true,"tools":[{"type":"web_search_20250305","name":"web_search"}],"messages":[{"role":"user","content":"search"}]})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.text().await.unwrap();
    assert!(
        stream.contains("server_tool_use") && stream.contains("web_search_tool_result"),
        "{stream}"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert!(!captured[0].to_string().contains("mixin_context"));
}

#[tokio::test]
async fn native_messages_opaque_history_and_server_tools_remain_passthrough() {
    for with_tool in [false, true] {
        let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
        let mut config = test_config(upstream_url);
        config.context.enabled = true;
        let database = tempfile::tempdir().unwrap();
        let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
        let mut body = json!({"model":"DeepSeek-V4-Flash-custom","max_tokens":1024,"stream":true,
            "messages":[{"role":"assistant","content":[{"type":"server_tool_use","id":"srv1","name":"code_execution","input":{"code":"1"}},{"type":"code_execution_tool_result","tool_use_id":"srv1","content":{"type":"code_execution_result","stdout":"1"}}]},{"role":"user","content":"next"}]});
        if with_tool {
            body["tools"] = json!([{"type":"code_execution_20250522","name":"code_execution"}]);
        }
        let initial = estimated_message_tokens(&gateway, &body).await;
        let mut history = body.clone();
        history["messages"][0]["content"][0]["input"]["code"] = json!("a".repeat(400));
        history["messages"][0]["content"][1]["content"]["stdout"] = json!("b".repeat(400));
        assert!(estimated_message_tokens(&gateway, &history).await >= initial + 190);
        assert!(requests.lock().unwrap().is_empty());
        let response = reqwest::Client::new()
            .post(format!("{gateway}/v1/messages"))
            .bearer_auth("gateway-key")
            .header("x-session-id", "native-opaque")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.text().await.unwrap();
        let captured = requests.lock().unwrap();
        assert_eq!(captured[0]["messages"], body["messages"]);
        assert!(!captured[0].to_string().contains("mixin_context"));
    }
}

#[tokio::test]
async fn forwards_client_anthropic_beta_to_provider_messages() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.providers[0].anthropic_beta = Some("existing-beta".to_owned());
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let request = json!({
        "model": "DeepSeek-V4-Flash-custom",
        "max_tokens": 1024,
        "stream": true,
        "messages": [{"role": "user", "content": "say hi"}]
    });

    let enabled = client
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .header("anthropic-beta", "context-1m-2025-08-07")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(enabled.status(), StatusCode::OK);
    let _ = enabled.text().await.unwrap();

    let plain = client
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(plain.status(), StatusCode::OK);
    let _ = plain.text().await.unwrap();

    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[0]["__anthropic_beta"],
        "existing-beta,context-1m-2025-08-07"
    );
    assert_eq!(captured[1]["__anthropic_beta"], "existing-beta");
}

/// Every `cache_control` breakpoint in a serialized Messages body.
fn cache_control_blocks(body: &Value) -> Vec<Value> {
    let tools = body["tools"].as_array().into_iter().flatten();
    let system = body["system"].as_array().into_iter().flatten();
    let messages = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|message| message["content"].as_array().into_iter().flatten());
    tools
        .chain(system)
        .chain(messages)
        .filter(|block| block.get("cache_control").is_some())
        .cloned()
        .collect()
}

#[tokio::test]
async fn responses_route_adds_anthropic_prompt_cache_breakpoints() {
    // Anthropic caches only what a `cache_control` breakpoint opts in, and a
    // Responses client cannot express one. Without these the gateway re-bills
    // an unchanged prefix as fresh input on every round.
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway_with_config(test_config(upstream_url)).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&responses_request())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body = &requests[0];
    let tools = body["tools"].as_array().unwrap();
    let system = body["system"].as_array().unwrap();
    let last_message = body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(
        tools.last().unwrap()["cache_control"],
        json!({"type": "ephemeral"}),
        "{body}"
    );
    assert_eq!(
        system.last().unwrap()["cache_control"],
        json!({"type": "ephemeral"}),
        "{body}"
    );
    assert_eq!(
        last_message["content"].as_array().unwrap().last().unwrap()["cache_control"],
        json!({"type": "ephemeral"}),
        "{body}"
    );
    assert_eq!(cache_control_blocks(body).len(), 3, "{body}");
}

#[tokio::test]
async fn gemini_route_adds_anthropic_prompt_cache_breakpoints() {
    // Gemini clients rely on the server's implicit cache and have no wire
    // field for a breakpoint either, so the Gemini ingress needs the same
    // treatment as Responses.
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway_with_config(test_config(upstream_url)).await;
    let response = reqwest::Client::new()
        .post(format!(
            "{gateway}/v1beta/models/DeepSeek-V4-Flash-custom:streamGenerateContent?alt=sse"
        ))
        .header("x-goog-api-key", "gateway-key")
        .json(&json!({
            "systemInstruction": {"parts": [{"text": "be terse"}]},
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "tools": [{"functionDeclarations": [{
                "name": "exec_command",
                "description": "run a command",
                "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}
            }]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body = &requests[0];
    assert_eq!(cache_control_blocks(body).len(), 3, "{body}");
    let tools = body["tools"].as_array().unwrap();
    let system = body["system"].as_array().unwrap();
    let last_message = body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(
        tools.last().unwrap()["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        system.last().unwrap()["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        last_message["content"].as_array().unwrap().last().unwrap()["cache_control"],
        json!({"type": "ephemeral"})
    );
}

#[tokio::test]
async fn native_messages_direct_route_adds_prompt_cache_breakpoints() {
    // The typed conversion drops `cache_control` from a native request that
    // carries no opaque blocks, so the direct route attaches the gateway's own
    // breakpoints instead of sending a body Anthropic will not cache.
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway_with_config(test_config(upstream_url)).await;
    let request = json!({
        "model": "DeepSeek-V4-Flash-custom",
        "max_tokens": 1024,
        "stream": true,
        "system": [{"type": "text", "text": "rules"}],
        "messages": [{"role": "user", "content": "say hi"}],
        "tools": [{"name": "exec_command", "description": "run", "input_schema": {"type": "object", "properties": {}}}]
    });
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body = &requests[0];
    let tools = body["tools"].as_array().unwrap();
    let system = body["system"].as_array().unwrap();
    let last_message = body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(
        tools.last().unwrap()["cache_control"],
        json!({"type": "ephemeral"}),
        "{body}"
    );
    assert_eq!(
        system.last().unwrap()["cache_control"],
        json!({"type": "ephemeral"}),
        "{body}"
    );
    assert_eq!(
        last_message["content"].as_array().unwrap().last().unwrap()["cache_control"],
        json!({"type": "ephemeral"}),
        "{body}"
    );
    assert_eq!(cache_control_blocks(body).len(), 3, "{body}");
}

#[tokio::test]
async fn native_messages_keep_client_prompt_cache_breakpoints() {
    // A native Messages client that reaches the context loop keeps its own
    // breakpoints verbatim, and one client breakpoint is enough to keep Mixin
    // from adding its own: extra markers would change the client's cache layout
    // and spend its budget.
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let database = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &database.path().join("context.db")).await;
    let request = json!({
        "model": "DeepSeek-V4-Flash-custom",
        "max_tokens": 1024,
        "stream": true,
        "system": [{"type": "text", "text": "rules"}],
        "messages": [{"role": "user", "content": [{"type": "text", "text": "say hi"}]}],
        "tools": [{"name": "exec_command", "description": "run", "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}}]
    });
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "native-cache")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body = &requests[0];
    assert_eq!(body["tools"][0], request["tools"][0], "{body}");
    assert_eq!(body["system"][0], request["system"][0], "{body}");
    assert_eq!(cache_control_blocks(body).len(), 1, "{body}");
}

#[tokio::test]
async fn native_messages_direct_route_skips_thinking_breakpoint() {
    // Anthropic rejects `cache_control` on a reasoning block, so a transcript
    // that ends on one keeps the breakpoint on the previous cacheable block.
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Thinking).await;
    let gateway = spawn_gateway_with_config(test_config(upstream_url)).await;
    let request = json!({
        "model": "DeepSeek-V4-Flash-custom",
        "max_tokens": 1024,
        "stream": true,
        "system": [{"type": "text", "text": "rules"}],
        "messages": [
            {"role": "user", "content": "say hi"},
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "hm", "signature": "sig"}]}
        ],
        "tools": [{"name": "exec_command", "description": "run", "input_schema": {"type": "object"}}]
    });
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body = &requests[0];
    assert_eq!(
        body["messages"][1]["content"][0]["type"], "thinking",
        "{body}"
    );
    assert!(
        body["messages"][1]["content"][0]
            .get("cache_control")
            .is_none(),
        "{body}"
    );
    // The breakpoint falls back to the newest cacheable block, the user turn.
    assert_eq!(
        body["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"}),
        "{body}"
    );
    assert_eq!(cache_control_blocks(body).len(), 3, "{body}");
}

fn screenshot_tool_result_body() -> Value {
    json!({
        "model": "DeepSeek-V4-Flash-custom",
        "max_tokens": 1024,
        "stream": true,
        "messages": [
            {"role": "user", "content": "take a screenshot"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_1", "name": "preview_screenshot", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                    {"type": "text", "text": "screenshot attached"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "AAAA"}}
                ]}
            ]}
        ]
    })
}

// Codex Mixin forwards Messages traffic to Anthropic-compatible upstreams that
// disagree on what a tool result may carry. The Messages API accepts media
// blocks there; stricter proxies model text only and answer a request with a
// screenshot in a tool result with `content.0.tool_result.content.1.image.source:
// Extra inputs are not permitted`. The media therefore travels as its own block
// of the same user turn, which every upstream accepts.
#[tokio::test]
async fn anthropic_messages_raise_tool_result_media_into_the_user_turn() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let config = test_config(upstream_url);
    let gateway = spawn_gateway_with_config(config).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&screenshot_tool_result_body())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();
    let requests = requests.lock().unwrap();
    let turn = &requests[0]["messages"][2]["content"];
    assert_eq!(turn[0]["type"], "tool_result", "{turn}");
    assert_eq!(
        turn[0]["content"],
        json!([{"type": "text", "text": "screenshot attached"}]),
        "{turn}"
    );
    assert_eq!(turn[1]["type"], "image", "{turn}");
    assert_eq!(
        turn[1]["source"],
        json!({"type": "base64", "media_type": "image/jpeg", "data": "AAAA"}),
        "{turn}"
    );
    assert_eq!(turn.as_array().map(Vec::len), Some(2), "{turn}");
}

fn parallel_screenshot_tool_result_body() -> Value {
    json!({
        "model": "DeepSeek-V4-Flash-custom",
        "max_tokens": 1024,
        "stream": true,
        "messages": [
            {"role": "user", "content": "take a screenshot and read the notes"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_1", "name": "preview_screenshot", "input": {}},
                {"type": "tool_use", "id": "toolu_2", "name": "read_file", "input": {"path": "notes.txt"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                    {"type": "text", "text": "screenshot attached"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "AAAA"}}
                ]},
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": "notes"}
            ]}
        ]
    })
}

// A turn can contain several parallel tool results. Placing the first
// screenshot before the second result would break Anthropic's rule that every
// `tool_result` block stays in a contiguous prefix, making the second
// `tool_use` look unanswered.
#[tokio::test]
async fn anthropic_messages_keep_parallel_tool_results_before_hoisted_media() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let config = test_config(upstream_url);
    let gateway = spawn_gateway_with_config(config).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&parallel_screenshot_tool_result_body())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();
    let requests = requests.lock().unwrap();
    let turn = &requests[0]["messages"][2]["content"];
    assert_eq!(turn[0]["type"], "tool_result", "{turn}");
    assert_eq!(turn[0]["tool_use_id"], "toolu_1", "{turn}");
    assert_eq!(turn[1]["type"], "tool_result", "{turn}");
    assert_eq!(turn[1]["tool_use_id"], "toolu_2", "{turn}");
    assert_eq!(turn[2]["type"], "image", "{turn}");
    assert_eq!(turn.as_array().map(Vec::len), Some(3), "{turn}");
}

fn two_screenshots_and_notes_body() -> Value {
    json!({
        "model": "DeepSeek-V4-Flash-custom",
        "max_tokens": 1024,
        "stream": true,
        "messages": [
            {"role": "user", "content": "compare two screenshots and read the notes"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_1", "name": "preview_left", "input": {}},
                {"type": "tool_use", "id": "toolu_2", "name": "preview_right", "input": {}},
                {"type": "tool_use", "id": "toolu_3", "name": "read_file", "input": {"path": "notes.txt"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                ]},
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "BBBB"}}
                ]},
                {"type": "tool_result", "tool_use_id": "toolu_3", "content": "notes"}
            ]}
        ]
    })
}

// Every hoisted media block belongs after the last tool result, not after the
// result that produced it. A turn whose media-bearing results are followed by
// a text result is the case that catches a per-result insertion: it strands
// the trailing `tool_result` behind two images.
#[tokio::test]
async fn anthropic_messages_keep_every_parallel_tool_result_before_hoisted_media() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let config = test_config(upstream_url);
    let gateway = spawn_gateway_with_config(config).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&two_screenshots_and_notes_body())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();
    let requests = requests.lock().unwrap();
    let turn = &requests[0]["messages"][2]["content"];
    assert_eq!(turn[0]["type"], "tool_result", "{turn}");
    assert_eq!(turn[0]["tool_use_id"], "toolu_1", "{turn}");
    assert_eq!(turn[1]["type"], "tool_result", "{turn}");
    assert_eq!(turn[1]["tool_use_id"], "toolu_2", "{turn}");
    assert_eq!(turn[2]["type"], "tool_result", "{turn}");
    assert_eq!(turn[2]["tool_use_id"], "toolu_3", "{turn}");
    assert_eq!(turn[3]["type"], "image", "{turn}");
    assert_eq!(turn[3]["source"]["data"], "AAAA", "{turn}");
    assert_eq!(turn[4]["type"], "image", "{turn}");
    assert_eq!(turn[4]["source"]["data"], "BBBB", "{turn}");
    assert_eq!(turn.as_array().map(Vec::len), Some(5), "{turn}");
}

#[tokio::test]
async fn native_messages_replay_omits_tool_images_without_restoring_stale_fields() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let url = format!("{gateway}/v1/messages");
    let image_url = png_data_url(16, 16);
    let (_, data) = image_url.split_once(";base64,").unwrap();
    let image = json!({
        "type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}
    });
    let cache_control = json!({"type": "ephemeral"});
    let caption = json!({
        "type": "text", "text": "screenshot attached", "cache_control": cache_control
    });
    let replay_caption = json!({"type": "text", "text": "screenshot attached"});
    let marker = json!({"type": "text", "text": TOOL_IMAGE_PLACEHOLDER});

    for (index, (original, replay)) in [
        (json!([image]), json!([marker])),
        (json!([image, caption]), json!([replay_caption, marker])),
        (json!([caption, image]), json!([replay_caption, marker])),
    ]
    .into_iter()
    .enumerate()
    {
        let session = format!("native-tool-image-{index}");
        let mut request = screenshot_tool_result_body();
        let result = &mut request["messages"][2]["content"][0];
        result["content"] = original;
        result["cache_control"] = cache_control.clone();
        result["is_error"] = json!(false);

        let response = client
            .post(&url)
            .bearer_auth("gateway-key")
            .header("x-session-id", &session)
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.text().await.unwrap().contains("message_stop"));

        request["messages"].as_array_mut().unwrap().extend([
            json!({"role": "assistant", "content": "hello codex"}),
            json!({"role": "user", "content": "describe it further"}),
        ]);
        let response = client
            .post(&url)
            .bearer_auth("gateway-key")
            .header("x-session-id", &session)
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.text().await.unwrap().contains("message_stop"));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), (index + 1) * 2);
        let fresh = &requests[index * 2]["messages"][2]["content"];
        assert_eq!(fresh[0]["type"], "tool_result");
        assert!(
            fresh[0]["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|part| part["type"] == "text")
        );
        assert_eq!(fresh[1]["type"], "image");
        assert_eq!(fresh[1]["source"]["type"], "base64");

        let replayed = &requests[index * 2 + 1]["messages"][2]["content"];
        assert_eq!(
            replayed,
            &json!([{
                "type": "tool_result", "tool_use_id": "toolu_1", "content": replay,
                "cache_control": cache_control, "is_error": false
            }]),
            "tool result variation {index}"
        );
    }
}

#[tokio::test]
async fn anthropic_messages_leave_text_only_tool_results_alone() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let config = test_config(upstream_url);
    let gateway = spawn_gateway_with_config(config).await;
    let mut body = screenshot_tool_result_body();
    body["messages"][2]["content"][0]["content"] = json!([{"type": "text", "text": "ok"}]);
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();
    let requests = requests.lock().unwrap();
    let turn = &requests[0]["messages"][2]["content"];
    assert_eq!(turn.as_array().map(Vec::len), Some(1), "{turn}");
    assert_eq!(turn[0]["content"], json!([{"type": "text", "text": "ok"}]));
}

fn client_style_web_search_sse() -> String {
    [
        json!({"type":"message_start","message":{"id":"msg_retry","type":"message","role":"assistant","content":[],"model":"Claude Sonnet 5","stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_ws","name":"web_search","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"OpenAI Codex\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ]
    .into_iter()
    .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
    .collect()
}

#[tokio::test]
async fn native_messages_backfills_and_rotates_gateway_user_id_on_hosted_web_search_retry() {
    let captured = Arc::new(Mutex::new(Vec::<(Option<String>, Value)>::new()));
    let log = Arc::clone(&captured);
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let log = Arc::clone(&log);
            async move {
                let hash_key = headers
                    .get("x-hash-key")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let attempt = {
                    let mut guard = log.lock().unwrap();
                    guard.push((hash_key, body));
                    guard.len()
                };
                let sse = if attempt == 1 {
                    client_style_web_search_sse()
                } else {
                    web_search_sse()
                };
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
    config.providers[0].request_policy.session_affinity_header = Some("x-hash-key".to_owned());
    let gateway = spawn_gateway_with_config(config).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "native-ws-retry")
        .json(&json!({
            "model": "DeepSeek-V4-Flash-custom",
            "max_tokens": 1024,
            "stream": true,
            "tools": [{"type": "web_search_20250305", "name": "web_search"}],
            "messages": [{"role": "user", "content": "search"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();

    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let first_header = calls[0].0.as_deref().expect("first x-hash-key");
    let second_header = calls[1].0.as_deref().expect("second x-hash-key");
    assert_ne!(first_header, second_header);
    assert_eq!(
        calls[0].1["metadata"]["user_id"].as_str(),
        Some(first_header)
    );
    assert_eq!(
        calls[1].1["metadata"]["user_id"].as_str(),
        Some(second_header)
    );
}

#[tokio::test]
async fn native_messages_preserves_client_metadata_user_id_across_hosted_web_search_retry() {
    let captured = Arc::new(Mutex::new(Vec::<(Option<String>, Value)>::new()));
    let log = Arc::clone(&captured);
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let log = Arc::clone(&log);
            async move {
                let hash_key = headers
                    .get("x-hash-key")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let attempt = {
                    let mut guard = log.lock().unwrap();
                    guard.push((hash_key, body));
                    guard.len()
                };
                let sse = if attempt == 1 {
                    client_style_web_search_sse()
                } else {
                    web_search_sse()
                };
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
    config.providers[0].request_policy.session_affinity_header = Some("x-hash-key".to_owned());
    let gateway = spawn_gateway_with_config(config).await;
    let client_metadata = json!({"user_id": "client-user-42", "trace": "keep-me"});
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "native-ws-client-meta")
        .json(&json!({
            "model": "DeepSeek-V4-Flash-custom",
            "max_tokens": 1024,
            "stream": true,
            "metadata": client_metadata,
            "tools": [{"type": "web_search_20250305", "name": "web_search"}],
            "messages": [{"role": "user", "content": "search"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.text().await.unwrap();

    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].0, calls[1].0);
    assert_eq!(calls[0].1["metadata"], client_metadata);
    assert_eq!(calls[1].1["metadata"], client_metadata);
}

async fn estimated_message_tokens(gateway: &str, body: &Value) -> u64 {
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/messages/count_tokens"))
        .header("x-api-key", "gateway-key")
        .json(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-codex-mixin-token-count"], "estimated");
    response.json::<Value>().await.unwrap()["input_tokens"]
        .as_u64()
        .unwrap()
}

#[tokio::test]
async fn messages_preflight_counts_visible_search_history_and_skips_opaque_payloads() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway(upstream).await;
    let mut body = json!({
        "model":"deepseek-v4-flash",
        "messages":[
            {"role":"assistant","content":[
                {"type":"server_tool_use","name":"web_search","id":"s","input":{"query":"weather"}},
                {"type":"web_search_tool_result","tool_use_id":"s","content":[
                    {"type":"web_search_result","url":"https://example.invalid/","title":"weather"}
                ]}
            ]},
            {"role":"user","content":"continue"}
        ]
    });
    let initial = estimated_message_tokens(&gateway, &body).await;
    body["messages"][0]["content"][1]["content"][0]["title"] = json!("x".repeat(400));
    let visible = estimated_message_tokens(&gateway, &body).await;
    assert!(visible >= initial + 90);
    body["messages"][0]["content"][1]["content"][0]["encrypted_content"] = json!("z".repeat(8000));
    body["messages"][0]["content"][1]["content"][0]["content"] =
        json!([{"type":"image","source":{"type":"base64","data":"z".repeat(8000)}}]);
    assert_eq!(estimated_message_tokens(&gateway, &body).await, visible);
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn messages_preflight_checks_the_official_binding_without_opening_a_login() {
    let home = tempfile::tempdir().unwrap();
    let auth_path = home.path().join("no-login.json");
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream.clone());
    config.official_responses_url = format!("{upstream}/v1/responses");
    config.codex_auth_path = auth_path.clone();
    config.official_selected_models = Some(vec!["gpt-5.5".to_owned()]);
    configure_default_official_fixture(&mut config, auth_path.clone());
    // The default catalog knows this unselected ID. A custom provider
    // selecting the same bare name must not override that rejection.
    config
        .default_openai_provider
        .as_mut()
        .unwrap()
        .cached_models
        .push(ProviderModel {
            id: "panel-a".to_owned(),
            ..Default::default()
        });
    let gateway = spawn_gateway_with_config(config).await;
    let body = json!({"model":"codex-auto-review","messages":[{"role":"user","content":"abcd"}]});
    assert_eq!(estimated_message_tokens(&gateway, &body).await, 5);
    let client = reqwest::Client::new();
    for path in ["messages/count_tokens", "messages"] {
        let response = client
            .post(format!("{gateway}/v1/{path}"))
            .bearer_auth("gateway-key")
            .json(&json!({"model":"panel-a","max_tokens":64,"messages":[{"role":"user","content":"abcd"}]}))
            .send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        assert!(
            response
                .text()
                .await
                .unwrap()
                .contains("official model is not selected")
        );
    }
    assert!(!auth_path.exists());
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn messages_preflight_rejects_colliding_names_and_delisted_review_overrides() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    let mut other = config.providers[0].clone();
    config.providers[0].auto_review_model = Some("unlisted-review".to_owned());
    config.providers[0]
        .selected_models
        .push("unlisted-review".to_owned());
    other.id = "second".to_owned();
    other.cached_models.push(ProviderModel {
        id: "codex-auto-review".to_owned(),
        ..Default::default()
    });
    other.selected_models.push("codex-auto-review".to_owned());
    config.providers.push(other);
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    for model in ["DeepSeek-V4-Flash", "codex-auto-review", "gpt-5.5"] {
        let response = client
            .post(format!("{gateway}/v1/messages/count_tokens"))
            .bearer_auth("gateway-key")
            .json(&json!({"model":model,"messages":[{"role":"user","content":"hello"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{model}");
    }
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn messages_preflight_counts_prompt_and_tools_without_sending_a_turn() {
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let upstream = spawn_router(Router::new().fallback(move || {
        seen.fetch_add(1, Ordering::SeqCst);
        async { StatusCode::BAD_GATEWAY }
    }))
    .await;
    let image_url = format!("{upstream}/not-an-image");
    let mut config = test_config(upstream);
    config.providers[0].selected_models = vec!["DeepSeek-V4-Flash".to_owned()];
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let url = format!("{gateway}/v1/messages/count_tokens");
    let post_count = |body: &Value| {
        client
            .post(&url)
            .header("x-api-key", "gateway-key")
            .json(body)
    };
    let mut body = json!({
        "model":"DeepSeek-V4-Flash-custom",
        "messages":[{"role":"user","content":"abcd"}]
    });
    let response = post_count(&body).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-codex-mixin-token-count"], "estimated");
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"input_tokens":5})
    );

    body["system"] = json!([{"type":"text","text":"\u{7b80}\u{77ed}\u{56de}\u{7b54}"}]);
    body["tools"] = json!([{"name":"read","input_schema":{"type":"object"}}]);
    let with_tools = post_count(&body)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let baseline = with_tools["input_tokens"].as_u64().unwrap();
    assert!(baseline > 8, "{with_tools}");
    let image = png_data_url(256, 256);
    let (_, data) = image.split_once(',').unwrap();
    body["messages"] = json!([
        {"role":"user","content":"abcd"},
        {"role":"assistant","content":[{"type":"tool_use","id":"t","name":"read","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":[
            {"type":"text","text":"result"},
            {"type":"tool_reference","tool_name":"read"},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":data}}
        ]}]}
    ]);
    let with_image = post_count(&body)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let image_budget = with_image["input_tokens"].as_u64().unwrap() - baseline;
    assert!((1296..1400).contains(&image_budget), "{with_image}");
    body["max_tokens"] = json!(9999);
    body["metadata"] = json!({"user_id":"ignored-user-metadata"});
    body["messages"][2]["content"][0]["content"][2]["source"] =
        json!({"type":"url","url":image_url});
    assert_eq!(
        post_count(&body)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap(),
        with_image
    );

    for model in ["Kimi-K2.7-Code-custom", "unknown-custom"] {
        body["model"] = json!(model);
        assert_eq!(
            post_count(&body).send().await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
    body["model"] = json!("DeepSeek-V4-Flash-custom");
    for messages in [
        json!([]),
        json!([{"role":"user","content":true}]),
        json!([{"role":"user","content":[{"type":"image","source":{}}]}]),
    ] {
        body["messages"] = messages;
        assert_eq!(
            post_count(&body).send().await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}
