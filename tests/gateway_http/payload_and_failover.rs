use super::*;

#[tokio::test]
async fn replays_tool_images_as_markers_and_forwards_only_the_fresh_one() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let client = reqwest::Client::new();
    let old_image = png_data_url(2000, 1000);
    let latest_image = png_data_url(2000, 1000);
    let mut request = responses_request();
    request["input"].as_array_mut().unwrap().extend([
        json!({
            "type": "function_call",
            "call_id": "call_old_image",
            "name": "view_image",
            "arguments": "{}"
        }),
        json!({
            "type": "function_call_output",
            "call_id": "call_old_image",
            "output": [
                {"type":"input_text","text":"old screenshot"},
                {"type":"input_image","image_url":old_image}
            ]
        }),
        json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type":"output_text","text":"looked at it"}]
        }),
        json!({
            "type": "function_call",
            "call_id": "call_latest_image",
            "name": "view_image",
            "arguments": "{}"
        }),
        json!({
            "type": "function_call_output",
            "call_id": "call_latest_image",
            "output": [
                {"type":"input_text","text":"latest screenshot"},
                {"type":"input_image","image_url":latest_image}
            ]
        }),
    ]);
    assert!(request.to_string().contains("data:image/png;base64,"));

    let response = client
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

    let upstream_request = requests.lock().unwrap()[0].clone();
    let tool_results = upstream_request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| {
            message
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter(|block| block["type"] == "tool_result")
        .collect::<Vec<_>>();
    assert_eq!(tool_results.len(), 2);
    // The replayed result must stay byte-stable across turns, so its image is
    // gone and replaced by a marker the model can see.
    assert_eq!(
        tool_results[0]["content"],
        json!([
            {"type":"text","text":"old screenshot"},
            {"type":"text","text":TOOL_IMAGE_PLACEHOLDER}
        ])
    );
    // The fresh result is new in this request, so inlining it costs no cached
    // prefix and the model can actually look at the screenshot. The image rides
    // beside the tool result, not inside it, because stricter Anthropic
    // upstreams only model text there.
    assert_eq!(
        tool_results[1]["content"],
        json!([{"type":"text","text":"latest screenshot"}])
    );
    let fresh_turn = upstream_request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| {
            message["content"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "image"))
        })
        .expect("the fresh tool image left the conversation entirely");
    let source = &fresh_turn["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["type"] == "image")
        .expect("the fresh tool image is not a block of its own")["source"];
    assert_eq!(source["type"], "base64");
    assert_eq!(source["media_type"], "image/jpeg");
    assert!(
        base64_png_dimensions(source["data"].as_str().unwrap()) == (1568, 784),
        "fresh tool image was not downscaled to the vision budget"
    );
    assert!(
        !upstream_request
            .to_string()
            .contains("older tool image omitted")
    );
}

#[tokio::test]
async fn accepts_a_single_image_request_larger_than_sixteen_mib() {
    let received_bytes = Arc::new(AtomicUsize::new(0));
    let received_bytes_for_route = received_bytes.clone();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |body: Body| {
            let received_bytes = received_bytes_for_route.clone();
            async move {
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                received_bytes.store(body.len(), Ordering::SeqCst);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(text_sse()))
                    .unwrap()
            }
        }),
    );
    let upstream_url = spawn_router(upstream).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let mut request = responses_request();
    let image_bytes = vec![0u8; 13 * 1024 * 1024];
    let image_url = format!(
        "data:image/unknown;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(image_bytes)
    );
    request["input"].as_array_mut().unwrap().push(json!({
        "type":"message",
        "role":"user",
        "content":[{"type":"input_image","image_url":image_url}]
    }));
    assert!(request.to_string().len() > 16 * 1024 * 1024);

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert!(received_bytes.load(Ordering::SeqCst) > 16 * 1024 * 1024);
}

#[tokio::test]
async fn accepts_a_websocket_request_larger_than_sixteen_mib() {
    let received_bytes = Arc::new(AtomicUsize::new(0));
    let received_bytes_for_route = received_bytes.clone();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |body: Body| {
            let received_bytes = received_bytes_for_route.clone();
            async move {
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                received_bytes.store(body.len(), Ordering::SeqCst);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(text_sse()))
                    .unwrap()
            }
        }),
    );
    let upstream_url = spawn_router(upstream).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let websocket_url = gateway_url.replacen("http://", "ws://", 1);
    let mut websocket_request = format!("{websocket_url}/v1/responses")
        .into_client_request()
        .unwrap();
    websocket_request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    let (mut socket, _) = connect_async(websocket_request).await.unwrap();
    let mut body = responses_request();
    body["type"] = json!("response.create");
    body["input"].as_array_mut().unwrap().push(json!({
        "type":"message",
        "role":"user",
        "content":[{
            "type":"input_text",
            "text":"x".repeat(16 * 1024 * 1024)
        }]
    }));
    let body = body.to_string();
    assert!(body.len() > 16 * 1024 * 1024);

    socket.send(WsMessage::Text(body.into())).await.unwrap();

    let frames = websocket_response_frames(&mut socket).await.join("\n");
    assert!(frames.contains("\"type\":\"response.completed\""));
    assert!(received_bytes.load(Ordering::SeqCst) > 16 * 1024 * 1024);
}

#[tokio::test]
async fn retries_one_provider_413_with_the_payload_fallback_profile() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let attempts_for_route = attempts.clone();
    let requests_for_route = requests.clone();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |body: Body| {
            let attempts = attempts_for_route.clone();
            let requests = requests_for_route.clone();
            async move {
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                requests
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice::<Value>(&body).unwrap());
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Response::builder()
                        .status(StatusCode::PAYLOAD_TOO_LARGE)
                        .body(Body::from("request too large"))
                        .unwrap();
                }
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(text_sse()))
                    .unwrap()
            }
        }),
    );
    let upstream_url = spawn_router(upstream).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let mut request = responses_request();
    request["input"].as_array_mut().unwrap().push(json!({
        "type":"message",
        "role":"user",
        "content":[{"type":"input_image","image_url":png_data_url(3000, 1500)}]
    }));

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let recorded = requests.lock().unwrap();
    let source = recorded[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| {
            message
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .find(|block| block["type"] == "image")
        .unwrap()
        .get("source")
        .unwrap();
    assert_eq!(source["media_type"], "image/jpeg");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(source["data"].as_str().unwrap())
        .unwrap();
    let image = image::load_from_memory(&decoded).unwrap();
    assert_eq!((image.width(), image.height()), (768, 384));
}

async fn spawn_failover_upstream(primary_status: StatusCode) -> (String, Arc<Mutex<Vec<Value>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_for_route = requests.clone();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |body: Body| {
            let requests = requests_for_route.clone();
            async move {
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let body = serde_json::from_slice::<Value>(&body).unwrap();
                let primary = body["model"] == "DeepSeek-V4-Flash";
                requests.lock().unwrap().push(body);
                if primary {
                    let error = if primary_status == StatusCode::NOT_FOUND {
                        r#"{"error":{"code":"model_not_found","message":"model no longer offered"}}"#
                    } else {
                        "primary unavailable"
                    };
                    return Response::builder()
                        .status(primary_status)
                        .body(Body::from(error))
                        .unwrap();
                }
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(text_sse()))
                    .unwrap()
            }
        }),
    );
    (spawn_router(upstream).await, requests)
}

fn failover_config(upstream_url: String) -> GatewayConfig {
    let mut config = test_config(upstream_url);
    config.failover_routes = vec![FailoverRoute {
        source: "DeepSeek-V4-Flash-custom".to_owned(),
        fallbacks: vec!["panel-a-custom".to_owned()],
        ..FailoverRoute::default()
    }];
    config
}

#[tokio::test]
async fn fails_over_to_the_next_model_after_an_upstream_server_error() {
    assert_fallback_after_upstream_error(StatusCode::SERVICE_UNAVAILABLE).await;
}

#[tokio::test]
async fn hosted_search_follows_each_target_behind_named_and_flat_model_ids() {
    let (upstream, requests) = spawn_failover_upstream(StatusCode::SERVICE_UNAVAILABLE).await;
    let mut config = failover_config(upstream);
    config.enable_web_search_tool = true;
    config.failover_routes[0].id = Some("books".into());
    let provider = &mut config.providers[0];
    provider.cached_models[0].supports_web_search = Some(true);
    provider.cached_models.push(ProviderModel {
        id: "lab/shelf".into(),
        supports_web_search: Some(true),
        ..Default::default()
    });
    provider.selected_models.push("lab/shelf".into());
    let gateway = spawn_gateway_with_config(config).await;
    let alias = format!(
        "mixin-flat-v1-{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("lab/shelf-custom")
    );
    let client = reqwest::Client::new();
    for (model, external) in [
        ("auto/books", true),
        (alias.as_str(), true),
        (alias.as_str(), false),
    ] {
        let mut request = responses_request();
        request["model"] = json!(model);
        request["tools"] = json!([
            {"type":"function","name":"lookup","parameters":{"type":"object"}},
            {"type":"web_search","external_web_access":external,
             "filters":{"allowed_domains":["books.example"]}}
        ]);
        let response = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&request)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.contains("response.completed") && body.contains(model),
            "{body}"
        );
    }

    let wires = requests.lock().unwrap();
    assert_eq!(wires.len(), 4);
    assert_eq!(wires[0]["model"], "DeepSeek-V4-Flash");
    assert_eq!(wires[1]["model"], "panel-a");
    assert_eq!(wires[2]["model"], "lab/shelf");
    for request in [&wires[0], &wires[2]] {
        assert_eq!(request["tools"][1]["type"], "web_search_20250305");
        assert_eq!(
            request["tools"][1]["allowed_domains"],
            json!(["books.example"])
        );
    }
    // A backup with unknown search support must not inherit the primary's
    // capability. The client can also exclude live access on a capable route.
    for request in [&wires[1], &wires[3]] {
        assert_eq!(request["tools"].as_array().unwrap().len(), 1);
        assert_eq!(request["tools"][0]["name"], "lookup");
    }
}

#[tokio::test]
async fn fails_over_on_upstream_model_not_found_before_catalog_refresh() {
    assert_fallback_after_upstream_error(StatusCode::NOT_FOUND).await;
}

async fn assert_fallback_after_upstream_error(status: StatusCode) {
    let (upstream_url, requests) = spawn_failover_upstream(status).await;
    let mut config = failover_config(upstream_url);
    // The working backup stays in configured slot 2 despite catalog gaps.
    config.failover_routes[0].fallbacks = vec![
        "missing-before-custom".to_owned(),
        "panel-a-custom".to_owned(),
        "missing-after-custom".to_owned(),
    ];
    let gateway_url = spawn_gateway_with_config(config).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&responses_request())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("failover_status"));
    assert!(body.contains("answering with panel-a-custom"));
    assert!(body.contains("response.completed"));
    let next = failover_request(&gateway_url, "DeepSeek-V4-Flash-custom").await;
    assert!(next.contains("response.completed"), "{next}");
    let recorded = requests.lock().unwrap();
    let models: Vec<_> = recorded
        .iter()
        .map(|request| request["model"].clone())
        .collect();
    let primary = json!("DeepSeek-V4-Flash");
    let backup = json!("panel-a");
    let expected = if status == StatusCode::SERVICE_UNAVAILABLE {
        vec![primary, backup.clone(), backup]
    } else {
        vec![primary.clone(), backup.clone(), primary, backup]
    };
    assert_eq!(models, expected);
}

async fn failover_request(gateway: &str, model: &str) -> String {
    let mut body = responses_request();
    body["model"] = json!(model);
    reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&body)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
}

async fn timeout_config(upstream: Router, with_failover: bool) -> GatewayConfig {
    let url = spawn_router(upstream).await;
    let mut config = if with_failover {
        failover_config(url)
    } else {
        test_config(url)
    };
    config.request_timeout = Duration::from_secs(1);
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    config
}

async fn timeout_request(upstream: Router, with_failover: bool) -> reqwest::Response {
    let gateway = spawn_gateway_with_config(timeout_config(upstream, with_failover).await).await;
    send_timeout_request(
        &reqwest::Client::new(),
        &gateway,
        "/v1/responses",
        responses_request(),
    )
    .await
}

const COMPLETED_RESPONSE: &str = concat!(
    "event: response.completed\n",
    r#"data: {"type":"response.completed","response":{"id":"resp_done","status":"completed","output":["#,
    r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}]}}"#,
    "\n\n",
);

fn active_responses_upstream(delayed_headers: bool) -> Router {
    Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| async move {
        assert_eq!(body["stream"], true);
        let heartbeats = if delayed_headers {
            tokio::time::sleep(Duration::from_millis(500)).await;
            4
        } else {
            6
        };
        let stream = async_stream::stream! {
            yield Ok::<_, std::convert::Infallible>("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"first\"}\n\n");
            // Heartbeats are transport activity even without a complete model event.
            for _ in 0..heartbeats {
                tokio::time::sleep(Duration::from_millis(200)).await;
                yield Ok(": keepalive\n\n");
            }
            yield Ok("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"last\"}\n\n");
            yield Ok(COMPLETED_RESPONSE);
        };
        ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(stream))
    }))
}

fn collected_requests() -> [(&'static str, Value, &'static str); 4] {
    let model = "DeepSeek-V4-Flash-custom";
    let messages = json!([{"role":"user","content":"hello"}]);
    [
        (
            "/v1/responses",
            json!({"model":model,"input":"hello","stream":false}),
            "/output/0/content/0/text",
        ),
        (
            "/v1/chat/completions",
            json!({"model":model,"messages":messages,"stream":false}),
            "/choices/0/message/content",
        ),
        (
            "/v1/messages",
            json!({"model":model,"messages":messages,"max_tokens":16}),
            "/content/0/text",
        ),
        (
            "/v1beta/models/DeepSeek-V4-Flash-custom:generateContent",
            json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}]}),
            "/candidates/0/content/parts/0/text",
        ),
    ]
}

async fn send_timeout_request(
    client: &reqwest::Client,
    gateway: &str,
    path: &str,
    body: Value,
) -> reqwest::Response {
    client
        .post(format!("{gateway}{path}"))
        .bearer_auth("gateway-key")
        .json(&body)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn responses_timeout_collected_adapters_finish_on_completion_before_eof() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let upstream = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            assert_eq!(body["stream"], true);
            seen.fetch_add(1, Ordering::SeqCst);
            async {
                let stream = async_stream::stream! {
                    yield Ok::<_, std::convert::Infallible>(COMPLETED_RESPONSE);
                    std::future::pending::<()>().await;
                };
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from_stream(stream),
                )
            }
        }),
    );
    let gateway = spawn_gateway_with_config(timeout_config(upstream, false).await).await;
    let client = reqwest::Client::new();
    for (index, (path, body, text)) in collected_requests().into_iter().enumerate() {
        let response = send_timeout_request(&client, &gateway, path, body).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let payload: Value = response.json().await.unwrap();
        assert_eq!(
            payload.pointer(text).and_then(Value::as_str),
            Some("done"),
            "{path}: {payload}"
        );
        assert!(payload.get("error").is_none(), "{path}: {payload}");
        assert_eq!(calls.load(Ordering::SeqCst), index + 1, "{path}");
    }
}

#[tokio::test]
async fn responses_timeout_keeps_collected_adapters_on_the_total_deadline() {
    let gateway =
        spawn_gateway_with_config(timeout_config(active_responses_upstream(true), false).await)
            .await;
    let client = reqwest::Client::new();
    let checks = collected_requests().into_iter().map(|(path, body, _)| {
        let send = send_timeout_request(&client, &gateway, path, body);
        async move {
            let response = send.await;
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{path}");
            let payload: Value = response.json().await.unwrap();
            // The localized stream failure is relayed once, not wrapped again.
            assert_eq!(
                payload["error"]["message"],
                "The request timed out. Check your network and try again. If a model is slow to respond, switch to another one. (Technical details: upstream request timed out)",
                "{path}: {payload}"
            );
        }
    });
    // A simultaneous WebSocket turn uses the same provider and no explicit
    // stream field; the client's delivery mode must stay request-local.
    let ws = async {
        let mut request = format!("{}/v1/responses", gateway.replacen("http://", "ws://", 1))
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
        let (mut socket, _) = connect_async(request).await.unwrap();
        let mut body = responses_request();
        body.as_object_mut().unwrap().remove("stream");
        body["type"] = json!("response.create");
        socket
            .send(WsMessage::Text(body.to_string().into()))
            .await
            .unwrap();
        let frames =
            tokio::time::timeout(WS_RESPONSE_TIMEOUT, websocket_response_frames(&mut socket))
                .await
                .unwrap();
        assert!(
            frames.last().unwrap().contains("response.completed"),
            "{frames:?}"
        );
    };
    tokio::join!(join_all(checks), ws);
}

#[tokio::test]
async fn responses_defaults_to_json_with_mapped_output_and_usage() {
    let (upstream, requests) = spawn_mock_upstream(MockMode::Text).await;
    let gateway = spawn_gateway(upstream).await;
    let model = "DeepSeek-V4-Flash-custom";
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({"model":model,"input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["object"], "response");
    assert_eq!(body["model"], model);
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["content"][0]["text"], "hello codex");
    assert!(body["usage"]["total_tokens"].as_u64().unwrap() > 0);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["stream"], true);
}

#[tokio::test]
async fn responses_timeout_keeps_the_original_deadline_for_a_slow_error_body() {
    let upstream = Router::new().route("/v1/responses", post(|Json(body): Json<Value>| async move {
        if body["model"] == "panel-a" {
            return ([(header::CONTENT_TYPE, "text/event-stream")],
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n").into_response();
        }
        // Both the header wait and the trickling body fit in one second
        // separately. Only an absolute deadline cuts this attempt short.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let stream = async_stream::stream! {
            yield Ok::<_, std::convert::Infallible>("{");
            for _ in 0..4 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                yield Ok(" ");
            }
            yield Ok("\"error\":\"too late\"}");
        };
        (StatusCode::SERVICE_UNAVAILABLE, [(header::CONTENT_TYPE,"application/json")], Body::from_stream(stream)).into_response()
    }));
    let body = timeout_request(upstream, true).await.text().await.unwrap();
    assert!(
        body.contains("failed (timeout), answering with panel-a-custom"),
        "{body}"
    );
    assert!(body.contains("event: response.completed"), "{body}");
}

#[tokio::test]
async fn responses_timeout_allows_active_body_past_the_deadline() {
    let upstream = active_responses_upstream(false);
    let body = timeout_request(upstream, false)
        .await
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("\"first\""), "{body}");
    assert!(body.contains("\"last\""), "{body}");
    assert_eq!(
        body.matches("event: response.completed").count(),
        1,
        "{body}"
    );
    assert!(!body.contains("response.failed"), "{body}");
}

#[tokio::test]
async fn responses_timeout_bounds_idle_reads_and_never_replays_partial_output() {
    for partial in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let upstream = Router::new().route("/v1/responses", post(move |Json(_): Json<Value>| {
            seen.fetch_add(1, Ordering::SeqCst);
            async move {
                let stream = async_stream::stream! {
                    if partial {
                        yield Ok::<_, std::convert::Infallible>("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n");
                    }
                    std::future::pending::<()>().await;
                };
                ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(stream))
            }
        }));
        let body = timeout_request(upstream, partial)
            .await
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body.contains("\"partial\""), partial, "{body}");
        assert_eq!(body.matches("event: response.failed").count(), 1, "{body}");
        assert!(body.contains("upstream stream timed out"), "{body}");
        assert!(!body.contains("response.completed"), "{body}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn responses_cut_before_output_can_still_use_the_configured_backup() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let upstream = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            seen.lock().unwrap().push(body["model"].clone());
            async move {
                let data = if body["model"] == "panel-a" {
                    COMPLETED_RESPONSE
                } else {
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_cut\"}}\n\n"
                };
                ([(header::CONTENT_TYPE, "text/event-stream")], data)
            }
        }),
    );
    let body = timeout_request(upstream, true)
        .await
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        body.matches("event: response.completed").count(),
        1,
        "{body}"
    );
    assert!(!body.contains("response.failed") && !body.contains("resp_cut"));
    assert_eq!(*calls.lock().unwrap(), ["DeepSeek-V4-Flash", "panel-a"]);
}

#[tokio::test]
async fn responses_named_terminal_without_json_type_never_replays_on_a_backup() {
    for status in ["completed", "incomplete"] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let upstream = Router::new().route(
            "/v1/responses",
            post(move |Json(body): Json<Value>| {
                seen.fetch_add(1, Ordering::SeqCst);
                async move {
                    let event = json!({"response":{"id":"resp_primary","model":body["model"],"status":status,"usage":{"input_tokens":13},"output":[]}});
                    ([(header::CONTENT_TYPE,"text/event-stream")], format!("event: response.{status}\ndata: {event}\n\n"))
                }
            }),
        );
        let text = timeout_request(upstream, true)
            .await
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            text.contains(&format!("event: response.{status}")),
            "{text}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{text}");
        assert!(!text.contains("failover_status"), "{text}");
    }
}

#[tokio::test]
async fn responses_cut_after_output_reports_one_failure_without_replaying_the_request() {
    for (prefix, tail) in [
        ("event: response.created\n", ""),
        ("", "data: {\"type\":\"response.out"),
        ("event: message\n", "data: [DONE]\n\n"),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let upstream = Router::new().route("/v1/responses", post(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            async move {
                let wire = concat!(
                    "data: ",
                    r#"{"type":"response.created","response":{"id":"resp_cut","status":"in_progress"}}"#, "\n\n",
                    "event: response.output_text.delta\ndata: ",
                    r#"{"type":"response.output_text.delta","delta":"partial"}"#, "\n\n",
                );
                ([(header::CONTENT_TYPE, "text/event-stream")], format!("{prefix}{wire}{tail}"))
            }
        }));
        let mut bytes = timeout_request(upstream, true)
            .await
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .to_vec();
        let events = drain_events(&mut bytes);
        assert!(bytes.is_empty(), "{tail:?}");
        assert_eq!(events.len(), 3, "{events:?}");
        assert_eq!(
            events[1].event.as_deref(),
            Some("response.output_text.delta")
        );
        assert_eq!(events[2].event.as_deref(), Some("response.failed"));
        let failure: Value = serde_json::from_str(&events[2].data).unwrap();
        assert_eq!(failure["response"]["id"], "resp_cut");
        assert_eq!(failure["response"]["model"], "DeepSeek-V4-Flash-custom");
        assert_eq!(failure["response"]["status"], "failed");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn responses_usage_stops_at_the_same_terminal_as_the_client() {
    let progress = json!({"type":"response.in_progress","response":{"id":"resp_cut","usage":{"input_tokens":11}}});
    let unmetered = json!({"type":"response.in_progress","response":{"id":"resp_cut"}});
    let completed = json!({"response":{"id":"resp_done","status":"completed","output":[],"usage":{"input_tokens":13}}});
    let completed = format!("event: response.completed\ndata: {completed}\n\n");
    let late_failure = json!({"type":"response.failed","response":{"id":"resp_ignored","usage":{"input_tokens":99}}});
    let late_success = json!({"type":"response.completed","response":{"id":"resp_ignored","usage":{"input_tokens":99}}});
    let early_done = format!("data: {progress}\n\ndata: [DONE]\n\n");
    // One HTTP body chunk can contain several complete events. Neither a
    // later error nor late usage can change the turn accepted by the mapper.
    for (wire, expected, tokens) in [
        (early_done.clone(), "failed", Some(11)),
        (
            format!("data: {unmetered}\n\ndata: [DONE]\n\n"),
            "failed",
            None,
        ),
        (
            format!("{completed}data: [DONE]\n\n"),
            "completed",
            Some(13),
        ),
        (
            format!("{completed}data: {late_failure}\n\n"),
            "completed",
            Some(13),
        ),
        (
            format!("{early_done}data: {late_success}\n\n"),
            "failed",
            Some(11),
        ),
    ] {
        let upstream = Router::new().route(
            "/v1/responses",
            post(move || {
                let wire = wire.clone();
                async move { ([(header::CONTENT_TYPE, "text/event-stream")], wire) }
            }),
        );
        let mut config = timeout_config(upstream, false).await;
        // The turn ledger is shared by other gateway fixtures.
        let provider = format!("cut-{}", uuid::Uuid::new_v4().simple());
        config.providers[0].id = provider.clone();
        let gateway = spawn_gateway_with_config(config).await;
        let mut body = responses_request();
        body["model"] = json!(format!("DeepSeek-V4-Flash-{provider}"));
        let client = reqwest::Client::new();
        let response = send_timeout_request(&client, &gateway, "/v1/responses", body).await;
        let text = response.error_for_status().unwrap().text().await.unwrap();
        assert_eq!(
            text.contains("event: response.failed"),
            expected == "failed",
            "{text}"
        );
        assert_eq!(
            text.contains("event: response.completed"),
            expected == "completed",
            "{text}"
        );
        let turn = recorded_provider_turn(&client, &gateway, &provider).await;
        assert_eq!(turn["status"], expected, "{turn}");
        assert_eq!(turn["input_tokens"].as_u64(), tokens);
        assert!(!text.contains("resp_ignored"), "{text}");
    }
}

async fn recorded_provider_turn(client: &reqwest::Client, gateway: &str, provider: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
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
            if let Some(turn) = turns.into_iter().next() {
                break turn;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn translated_messages_stop_at_the_first_error_even_with_a_later_message_stop() {
    // The current-thread runtime keeps this subscriber local to the HTTP test.
    let logs = tempfile::NamedTempFile::new().unwrap();
    let _capture = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(Arc::new(logs.reopen().unwrap()))
            .finish(),
    );
    let named = "event: error\ndata: {\"message\":\"https://private.invalid\"}\n\n";
    let typed_url =
        "data: {\"type\":\"error\",\"error\":{\"message\":\"https://private.invalid\"}}\n\n";
    let typed_string = "data: {\"type\":\"error\",\"error\":\"private.invalid\"}\n\n";
    let full = text_sse_with("partial");
    let (prefix, _) = full.split_once("event: message_delta").unwrap();
    // Simulate a relay appending a normal tail in the same write. Its 99
    // output tokens must not replace the last accepted counters, including
    // the 7 reported by the failure itself in the metered case.
    let late = concat!(
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":99}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    );
    let client = reqwest::Client::new();
    let generic = "upstream stream error";
    for (error, stream, output_tokens, expected) in [
        (named, true, 1, generic),
        (named, false, 1, generic),
        (typed_url, true, 1, generic),
        (typed_url, false, 1, generic),
        (typed_string, true, 1, generic),
        (typed_string, false, 1, generic),
        ("event: error\ndata: private.invalid\n\n", true, 1, generic),
        (
            "data: {\"error\":\"private.invalid\"}\n\n",
            true,
            1,
            generic,
        ),
        (
            "data: {\"type\":\"error\",\"error\":{\"message\":\"Bearer credential\"}}\n\n",
            true,
            1,
            generic,
        ),
        (
            "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"model\":\"snapshot\",\"usage\":{\"input_tokens\":10,\"output_tokens\":7},\"error\":{\"message\":\"private.invalid\"}}}\n\n",
            true,
            7,
            generic,
        ),
        (
            "data: {\"type\":\"error\",\"error\":{\"message\":\"fixture failure\"}}\n\n",
            true,
            1,
            "fixture failure",
        ),
        (
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
            true,
            1,
            "Overloaded",
        ),
    ] {
        let wire = format!("{prefix}{error}{late}");
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let upstream = Router::new().route(
            "/v1/messages",
            post(move || {
                seen.fetch_add(1, Ordering::SeqCst);
                let wire = wire.clone();
                async move { ([(header::CONTENT_TYPE, "text/event-stream")], wire) }
            }),
        );
        let provider = format!("error-{}", uuid::Uuid::new_v4().simple());
        let mut config = failover_config(spawn_router(upstream).await);
        config.providers[0].id = provider.clone();
        let model = format!("DeepSeek-V4-Flash-{provider}");
        config.failover_routes[0].source = model.clone();
        config.failover_routes[0].fallbacks = vec![format!("panel-a-{provider}")];
        let gateway = spawn_gateway_with_config(config).await;
        let mut body = responses_request();
        body["model"] = json!(model);
        body["stream"] = json!(stream);
        let response = send_timeout_request(&client, &gateway, "/v1/responses", body).await;
        let status = response.status();
        let result = response.text().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{error}: {result}");
        assert!(
            !result.contains("private.invalid") && !result.contains("Bearer credential"),
            "{result}"
        );
        assert!(result.contains(expected), "{result}");
        if stream {
            assert_eq!(status, StatusCode::OK);
            assert!(result.contains("partial"), "{result}");
            assert_eq!(
                result.matches("event: response.failed").count(),
                1,
                "{result}"
            );
            assert!(
                !result.contains("response.completed") && !result.contains("response.incomplete")
            );
        } else {
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{result}");
        }
        let turn = recorded_provider_turn(&client, &gateway, &provider).await;
        assert_eq!(turn["status"], "failed", "{error}: {turn}");
        assert_eq!(turn["error"], expected, "{turn}");
        assert_eq!(turn["input_tokens"], 10);
        assert_eq!(turn["output_tokens"], output_tokens);
        if error.contains("snapshot") {
            assert_eq!(turn["returned_model"], "snapshot");
        }
        assert!(!turn.to_string().contains("private.invalid"), "{turn}");
    }
    let logged = std::fs::read_to_string(logs.path()).unwrap();
    assert!(
        logged.contains("upstream response stream failed") && logged.contains("Overloaded"),
        "{logged}"
    );
    assert!(
        !logged.contains("private.invalid") && !logged.contains("Bearer credential"),
        "{logged}"
    );
}

#[tokio::test]
async fn translated_messages_allow_failover_only_before_output_and_ignore_errors_after_stop() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let model = body["model"].as_str().unwrap();
            seen.lock().unwrap().push(model.to_owned());
            let error = "event: error\ndata: {\"message\":\"unavailable\"}\n\n";
            let wire = if model == "DeepSeek-V4-Flash" {
                format!("{error}{}", text_sse_with("discarded"))
            } else {
                format!(
                    "data: {{\"type\":\"future_event\",\"error\":null}}\n\n{}{error}",
                    text_sse_with("backup")
                )
            };
            async move { ([(header::CONTENT_TYPE, "text/event-stream")], wire) }
        }),
    );
    let gateway = spawn_gateway_with_config(failover_config(spawn_router(upstream).await)).await;
    let result = failover_request(&gateway, "DeepSeek-V4-Flash-custom").await;
    assert_eq!(*calls.lock().unwrap(), ["DeepSeek-V4-Flash", "panel-a"]);
    assert!(
        result.contains("backup") && result.contains("response.completed"),
        "{result}"
    );
    assert!(
        !result.contains("discarded") && !result.contains("response.failed"),
        "{result}"
    );
}

#[tokio::test]
async fn anthropic_truncation_closes_usage_before_a_separate_message_stop() {
    for reason in ["model_context_window_exceeded", "max_tokens"] {
        let release = Arc::new(tokio::sync::Notify::new());
        let signal = release.clone();
        let upstream = spawn_router(Router::new().route(
            "/v1/messages",
            post(move |_body: bytes::Bytes| {
                let signal = signal.clone();
                async move {
                    let wire = async_stream::stream! {
                        let events = text_sse().replace("end_turn", reason);
                        let (prefix, _) = events.split_once("event: message_stop").unwrap();
                        yield Ok::<_, std::convert::Infallible>(prefix.to_owned());
                        // Force a real chunk boundary without a timing assumption.
                        signal.notified().await;
                        yield Ok("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_owned());
                    };
                    ([(header::CONTENT_TYPE,"text/event-stream")], Body::from_stream(wire))
                }
            }),
        )).await;
        let mut config = test_config(upstream);
        let provider = format!("limit-{}", uuid::Uuid::new_v4().simple());
        config.providers[0].id = provider.clone();
        let gateway = spawn_gateway_with_config(config).await;
        let mut body = responses_request();
        body["model"] = json!(format!("DeepSeek-V4-Flash-{provider}"));
        let client = reqwest::Client::new();
        let response = send_timeout_request(&client, &gateway, "/v1/responses", body).await;
        let wire = response.error_for_status().unwrap().text().await.unwrap();
        release.notify_one();
        assert_eq!(
            wire.matches("event: response.incomplete").count(),
            1,
            "{wire}"
        );
        let turn = recorded_provider_turn(&client, &gateway, &provider).await;
        assert_eq!(turn["status"], "completed", "{reason}: {turn}");
        assert_eq!(turn["input_tokens"], 10);
        assert_eq!(turn["output_tokens"], 2);
    }
}

#[tokio::test]
async fn responses_timeout_stops_at_the_terminal_event_without_waiting_for_eof() {
    for (status, escaped) in [
        ("completed", false),
        ("incomplete", false),
        ("failed", false),
        ("completed", true),
    ] {
        let upstream = Router::new().route("/v1/responses", post(move |Json(_): Json<Value>| async move {
            let stream = async_stream::stream! {
                let name = format!("response.{status}");
                let mut data = json!({"type": name, "response": {"status": status, "output": []}});
                if status == "failed" {
                    data["response"]["error"] = json!({"message": "fixture failure"});
                }
                let event = if escaped || status == "incomplete" { String::new() } else { format!("event: {name}\n") };
                let mut data = data.to_string();
                if escaped {
                    data = data.replace("response.completed", r"response\u002ecompleted");
                }
                yield Ok::<_, std::convert::Infallible>(format!("{event}data: {data}\n\n"));
                std::future::pending::<()>().await;
            };
            ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(stream))
        }));
        let body = timeout_request(upstream, false)
            .await
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        let events = drain_events(&mut body.as_bytes().to_vec());
        assert_eq!(events.len(), 1, "{body}");
        let payload: Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(payload["response"]["status"], status);
        if status == "failed" {
            assert_eq!(payload["response"]["error"]["message"], "fixture failure");
        }
    }
}

#[tokio::test]
async fn anthropic_context_window_stop_marks_the_partial_reply_across_gateway_clients() {
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post(|_body: bytes::Bytes| async {
            let wire =
                text_sse_with("partial").replace("end_turn", "model_context_window_exceeded");
            ([(header::CONTENT_TYPE, "text/event-stream")], wire)
        }),
    ))
    .await;
    let gateway = spawn_gateway(upstream).await;
    let client = reqwest::Client::new();
    for (path, mut body, text) in collected_requests() {
        if path == "/v1/messages" {
            // Keep the provider's precise stop reason on native Messages.
            body["stream"] = json!(true);
            let response = send_timeout_request(&client, &gateway, path, body).await;
            assert_eq!(response.status(), StatusCode::OK);
            let wire = response.text().await.unwrap();
            assert!(wire.contains("model_context_window_exceeded"), "{wire}");
            assert!(wire.contains("partial"), "{wire}");
            continue;
        }
        let response = send_timeout_request(&client, &gateway, path, body).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let reply: Value = response.json().await.unwrap();
        assert_eq!(
            reply.pointer(text).and_then(Value::as_str),
            Some("partial"),
            "{path}: {reply}"
        );
        match path {
            "/v1/responses" => {
                assert_eq!(reply["status"], "incomplete");
                assert_eq!(reply["incomplete_details"]["reason"], "max_output_tokens");
                assert_eq!(reply["usage"]["total_tokens"], 12);
            }
            "/v1/chat/completions" => {
                assert_eq!(reply["choices"][0]["finish_reason"], "length");
                assert_eq!(reply["usage"]["total_tokens"], 12);
            }
            _ => assert_eq!(reply["candidates"][0]["finishReason"], "MAX_TOKENS"),
        }
    }
    let response =
        send_timeout_request(&client, &gateway, "/v1/responses", responses_request()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut bytes = response.bytes().await.unwrap().to_vec();
    let terminals: Vec<Value> = drain_events(&mut bytes)
        .into_iter()
        .filter(|event| {
            matches!(
                event.event.as_deref(),
                Some("response.completed" | "response.incomplete" | "response.failed")
            )
        })
        .map(|event| serde_json::from_str(&event.data).unwrap())
        .collect();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0]["type"], "response.incomplete");
    assert_eq!(
        terminals[0]["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    assert_eq!(terminals[0]["response"]["usage"]["total_tokens"], 12);
}

#[tokio::test]
async fn responses_json_keeps_filtered_native_output_and_usage() {
    assert_native_incomplete("response.incomplete", "content_filter").await;
    // A contradictory event name must not let another adapter promote
    // filtered text to a successful completion.
    assert_native_incomplete("response.completed", "content_filter").await;
}

#[tokio::test]
async fn responses_json_keeps_native_reasoning_deadline_output_and_usage() {
    assert_native_incomplete("response.incomplete", "reasoning_deadline_exceeded").await;
}

async fn assert_native_incomplete(kind: &'static str, reason: &str) {
    let event = json!({"type":kind,"response":{
        "id":"resp_filtered","status":"incomplete","model":"DeepSeek-V4-Flash",
        "incomplete_details":{"reason":reason},
        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"visible"}]}],
        "usage":{"input_tokens":79,"output_tokens":13,"total_tokens":92}
    }});
    let upstream = Router::new().route(
        "/v1/responses",
        post(move || {
            let wire = format!("event: {kind}\ndata: {event}\n\n");
            async { ([(header::CONTENT_TYPE, "text/event-stream")], wire) }
        }),
    );
    let gateway = spawn_gateway_with_config(timeout_config(upstream, false).await).await;
    let mut body = responses_request();
    body["stream"] = json!(false);
    let response =
        send_timeout_request(&reqwest::Client::new(), &gateway, "/v1/responses", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let response: Value = response.json().await.unwrap();
    assert_eq!(response["status"], "incomplete");
    assert_eq!(response["incomplete_details"]["reason"], reason);
    assert_eq!(response["output"][0]["content"][0]["text"], "visible");
    assert_eq!(response["usage"]["total_tokens"], 92);

    // A consumer that cannot express this Responses status must not publish
    // the partial text as a normal completion.
    let chat = json!({"model":"DeepSeek-V4-Flash-custom","messages":[{"role":"user","content":"hi"}],"stream":false});
    let response = send_timeout_request(
        &reqwest::Client::new(),
        &gateway,
        "/v1/chat/completions",
        chat,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(!response.text().await.unwrap().contains("visible"));
}

#[tokio::test]
async fn responses_chat_finish_preserves_trailing_usage_and_partial_output() {
    let client = reqwest::Client::new();
    for (finish, reason) in [
        ("stop", None),
        ("length", Some("max_output_tokens")),
        ("content_filter", Some("content_filter")),
    ] {
        let upstream = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| async move {
                assert_eq!(body["stream_options"]["include_usage"], true);
                let text = json!({"choices":[{"index":0,"delta":{"content":"visible"},"finish_reason":null}]});
                let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]});
                let usage = json!({"choices":[],"usage":{"prompt_tokens":79,"completion_tokens":13,"total_tokens":92}});
                let wire = async_stream::stream! {
                    yield Ok::<_, std::convert::Infallible>(format!("data: {text}\n\ndata: {end}\n\n"));
                    // A separate packet may arrive well after the finish reason
                    // but still within the configured request deadline.
                    tokio::time::sleep(Duration::from_millis(750)).await;
                    yield Ok(format!("data: {usage}\n\ndata: [DONE]\n\n"));
                };
                ([(header::CONTENT_TYPE,"text/event-stream")], Body::from_stream(wire))
            }),
        );
        let mut config = timeout_config(upstream, false).await;
        config.request_timeout = Duration::from_secs(3);
        config.providers[0].protocol = ProviderProtocol::OpenAiChat;
        config.providers[0].api_path = "/v1/chat/completions".to_owned();
        let gateway = spawn_gateway_with_config(config).await;
        for stream in [false, true] {
            let mut body = responses_request();
            body["stream"] = json!(stream);
            let response = send_timeout_request(&client, &gateway, "/v1/responses", body).await;
            assert_eq!(response.status(), StatusCode::OK, "{finish} {stream}");
            let result: Value = if stream {
                let mut bytes = response.bytes().await.unwrap().to_vec();
                let terminals: Vec<Value> = drain_events(&mut bytes)
                    .into_iter()
                    .filter(|event| {
                        matches!(
                            event.event.as_deref(),
                            Some("response.completed" | "response.incomplete" | "response.failed")
                        )
                    })
                    .map(|event| serde_json::from_str(&event.data).unwrap())
                    .collect();
                assert_eq!(terminals.len(), 1);
                terminals[0]["response"].clone()
            } else {
                response.json().await.unwrap()
            };
            let status = if reason.is_some() {
                "incomplete"
            } else {
                "completed"
            };
            assert_eq!(result["status"], status, "{finish}");
            assert_eq!(result["incomplete_details"]["reason"], json!(reason));
            assert_eq!(result["output"][0]["content"][0]["text"], "visible");
            assert_eq!(result["usage"]["total_tokens"], 92, "{finish} {stream}");
        }
    }
}

#[tokio::test]
async fn responses_never_finishes_a_tool_on_a_chat_filter_stop() {
    for finish in ["content_filter", "content-filter", "sensitive"] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let upstream = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(_body): Json<Value>| {
                seen.fetch_add(1, Ordering::SeqCst);
                async move {
                    // Valid arguments alone must not authorize completing the call.
                    let tool = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                        "index":0,"id":"call_filtered","type":"function",
                        "function":{"name":"exec_command","arguments":"{}"}
                    }]},"finish_reason":null}]});
                    let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]});
                    let usage =
                        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2}});
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        format!("data: {tool}\n\ndata: {end}\n\ndata: {usage}\n\ndata: [DONE]\n\n"),
                    )
                }
            }),
        );
        let mut config = failover_config(spawn_router(upstream).await);
        configure_openai_chat(&mut config, "/v1/chat/completions");
        let gateway = spawn_gateway_with_config(config).await;
        let client = reqwest::Client::new();
        for stream in [false, true] {
            let mut body = responses_request();
            body["stream"] = json!(stream);
            let response = send_timeout_request(&client, &gateway, "/v1/responses", body).await;
            assert_eq!(response.status(), StatusCode::OK, "{finish}");
            let reply: Value = if stream {
                let mut bytes = response.bytes().await.unwrap().to_vec();
                let events = drain_events(&mut bytes);
                assert!(
                    !events.iter().any(|e| matches!(
                        e.event.as_deref(),
                        Some(
                            "response.output_item.done"
                                | "response.function_call_arguments.done"
                                | "response.completed"
                                | "response.failed"
                        )
                    )),
                    "{finish}"
                );
                let end: Value = serde_json::from_str(&events.last().unwrap().data).unwrap();
                assert_eq!(end["type"], "response.incomplete");
                end["response"].clone()
            } else {
                response.json().await.unwrap()
            };
            assert_eq!(reply["status"], "incomplete", "{finish}");
            assert_eq!(reply["incomplete_details"]["reason"], "content_filter");
            assert_eq!(reply["output"][0]["call_id"], "call_filtered");
            assert_eq!(reply["output"][0]["status"], "incomplete");
            assert_eq!(reply["usage"]["total_tokens"], 12);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2, "{finish}");
    }
}

#[tokio::test]
async fn responses_empty_filtered_chat_commits_before_waiting_for_late_usage() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let send_usage = Arc::new(tokio::sync::Notify::new());
    let gate = send_usage.clone();
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            seen.fetch_add(1, Ordering::SeqCst);
            let gate = gate.clone();
            async move {
                let wire = async_stream::stream! {
                    let finish = json!({"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]});
                    yield Ok::<_, std::convert::Infallible>(format!("data: {finish}\n\n"));
                    if body["model"] == "DeepSeek-V4-Flash" {
                        gate.notified().await;
                    }
                    let usage = json!({"choices":[],"usage":{"prompt_tokens":79,"completion_tokens":13}});
                    yield Ok(format!("data: {usage}\n\ndata: [DONE]\n\n"));
                };
                ([(header::CONTENT_TYPE,"text/event-stream")], Body::from_stream(wire))
            }
        }),
    );
    let mut config = failover_config(spawn_router(upstream).await);
    config.request_timeout = Duration::from_secs(60);
    config.providers[0].protocol = ProviderProtocol::OpenAiChat;
    config.providers[0].api_path = "/v1/chat/completions".to_owned();
    let gateway = spawn_gateway_with_config(config).await;
    // No visible delta can settle this attempt. The upstream finish must
    // release the response headers before the optional usage frame arrives.
    let response = tokio::time::timeout(
        Duration::from_secs(3),
        send_timeout_request(
            &reqwest::Client::new(),
            &gateway,
            "/v1/responses",
            responses_request(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    send_usage.notify_one();
    let mut bytes = response.bytes().await.unwrap().to_vec();
    let events = drain_events(&mut bytes);
    let last: Value = serde_json::from_str(&events.last().unwrap().data).unwrap();
    assert_eq!(last["type"], "response.incomplete");
    assert_eq!(
        last["response"]["incomplete_details"]["reason"],
        "content_filter"
    );
    assert_eq!(last["response"]["usage"]["total_tokens"], 92);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn responses_filtered_chat_keeps_partial_usage_at_the_request_deadline_without_replay() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            async {
                let wire = async_stream::stream! {
                    let finish = json!({"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]});
                    let text = json!({"choices":[{"index":0,"delta":{"content":"visible"}}],"usage":{"prompt_tokens":79,"completion_tokens":13}});
                    yield Ok::<_, std::convert::Infallible>(format!("data: {text}\n\ndata: {finish}\n\n"));
                    loop {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        yield Ok(": heartbeat\n\n".to_owned());
                    }
                };
                ([(header::CONTENT_TYPE,"text/event-stream")], Body::from_stream(wire))
            }
        }),
    );
    let mut config = failover_config(spawn_router(upstream).await);
    config.request_timeout = Duration::from_secs(1);
    config.providers[0].protocol = ProviderProtocol::OpenAiChat;
    config.providers[0].api_path = "/v1/chat/completions".to_owned();
    let gateway = spawn_gateway_with_config(config).await;
    let mut body = responses_request();
    body["stream"] = json!(false);
    let client = reqwest::Client::new();
    let response = tokio::time::timeout(
        Duration::from_secs(3),
        send_timeout_request(&client, &gateway, "/v1/responses", body),
    )
    .await
    .unwrap();
    let result: Value = response.error_for_status().unwrap().json().await.unwrap();
    assert_eq!(result["status"], "incomplete");
    assert_eq!(result["incomplete_details"]["reason"], "content_filter");
    assert_eq!(result["usage"]["total_tokens"], 92);
    assert_eq!(result["output"][0]["content"][0]["text"], "visible");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn responses_json_redacts_error_in_incomplete_document() {
    let upstream = Router::new().route(
        "/v1/responses",
        post(|| async {
            let event = json!({"type":"response.incomplete","response":{
                "status":"incomplete","incomplete_details":{"reason":"reasoning_deadline_exceeded"},
                "error":{"message":"Authorization: Bearer private-credential"}
            }});
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                format!("data: {event}\n\n"),
            )
        }),
    );
    let gateway = spawn_gateway_with_config(timeout_config(upstream, false).await).await;
    let mut body = responses_request();
    body["stream"] = json!(false);
    let response =
        send_timeout_request(&reqwest::Client::new(), &gateway, "/v1/responses", body).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(
        !response
            .text()
            .await
            .unwrap()
            .contains("private-credential")
    );
}

#[tokio::test]
async fn responses_json_withholds_sensitive_error_diagnostics() {
    for message in [
        "provider rejected Authorization: Bearer private-credential",
        "cannot reach https://internal.invalid/v1?key=private-credential",
        r#"headers={"X-Api-Key":"private-credential"}"#,
        "x-api-key=private-credential",
        r#"headers={"Cookie":"session=private-credential"}"#,
    ] {
        let upstream = Router::new().route(
            "/v1/responses",
            post(move || async move {
                let event = json!({"type":"error","message":message});
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!("event: error\ndata: {event}\n\n"),
                )
            }),
        );
        let gateway = spawn_gateway_with_config(timeout_config(upstream, false).await).await;
        let mut body = responses_request();
        body["stream"] = json!(false);
        let response =
            send_timeout_request(&reqwest::Client::new(), &gateway, "/v1/responses", body).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let result = response.text().await.unwrap();
        assert!(
            !result.contains("private-credential") && !result.contains("internal.invalid"),
            "{result}"
        );
    }
}

#[tokio::test]
async fn responses_json_preserves_the_upstream_error_message() {
    for error in [
        json!({"type":"error","message":"fixture failure","param":"private"}),
        json!({"type":"error","error":{"message":"fixture failure","param":"private"}}),
        json!({"type":"response.failed","response":{"status":"failed","error":{"message":"fixture failure","param":"private"}}}),
    ] {
        let upstream = Router::new().route(
            "/v1/responses",
            post(move || {
                let wire = format!(
                    "event: {}\ndata: {error}\n\n",
                    error["type"].as_str().unwrap()
                );
                async { ([(header::CONTENT_TYPE, "text/event-stream")], wire) }
            }),
        );
        let gateway = spawn_gateway_with_config(timeout_config(upstream, false).await).await;
        let mut body = responses_request();
        body["stream"] = json!(false);
        let response =
            send_timeout_request(&reqwest::Client::new(), &gateway, "/v1/responses", body).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let result: Value = response.json().await.unwrap();
        assert_eq!(result["error"]["message"], "fixture failure");
        assert!(!result.to_string().contains("private"));
    }
}

#[tokio::test]
async fn responses_json_rejects_invalid_completion_objects() {
    let client = reqwest::Client::new();
    for data in [r#"{"response":null}"#, r#"{"response":"private"}"#, "{"] {
        let upstream = Router::new().route(
            "/v1/responses",
            post(move || async move {
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!("event: response.completed\ndata: {data}\n\n"),
                )
            }),
        );
        let gateway = spawn_gateway_with_config(timeout_config(upstream, false).await).await;
        let mut body = responses_request();
        body["stream"] = json!(false);
        let response = send_timeout_request(&client, &gateway, "/v1/responses", body).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{data}");
        let body: Value = response.json().await.unwrap();
        assert!(body["error"]["message"].is_string());
        assert!(!body.to_string().contains("private"));
    }
}

#[tokio::test]
async fn responses_json_hides_other_protocol_urls_when_headers_time_out() {
    let logs = tempfile::NamedTempFile::new().unwrap();
    let _capture = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(Arc::new(logs.reopen().unwrap()))
            .finish(),
    );
    let client = reqwest::Client::new();
    for (protocol, api_path) in [
        (ProviderProtocol::OpenAiChat, "/v1/chat/completions"),
        (ProviderProtocol::AnthropicMessages, "/v1/messages"),
    ] {
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let upstream = Router::new().route(
            api_path,
            post(move |Json(_): Json<Value>| {
                seen.fetch_add(1, Ordering::SeqCst);
                async { std::future::pending::<StatusCode>().await }
            }),
        );
        let mut config = timeout_config(upstream, false).await;
        config.providers[0].protocol = protocol;
        config.providers[0].api_path = api_path.to_owned();
        let gateway = spawn_gateway_with_config(config).await;
        let mut body = responses_request();
        body["stream"] = json!(false);
        let response = send_timeout_request(&client, &gateway, "/v1/responses", body).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let message = response.text().await.unwrap();
        assert!(
            !message.contains("127.0.0.1") && !message.contains(api_path),
            "{message}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }
    let text = std::fs::read_to_string(logs.path()).unwrap();
    let failures: Vec<_> = text
        .lines()
        .filter(|line| line.contains("provider_attempt_failed"))
        .collect();
    assert_eq!(failures.len(), 2, "{failures:#?}");
    for protocol in ["OpenAiChat", "AnthropicMessages"] {
        assert!(
            failures.iter().any(|line| {
                line.contains("provider_id=\"custom\"")
                    && line.contains("upstream_model_id=\"DeepSeek-V4-Flash\"")
                    && line.contains("catalog_slug=\"DeepSeek-V4-Flash-custom\"")
                    && line.contains(&format!("protocol={protocol}"))
                    && line.contains("error_kind=\"timeout\"")
                    && line.contains("next_step=\"check_provider_latency\"")
                    && !line.contains("http_status=")
                    && !line.contains("127.0.0.1")
            }),
            "{failures:#?}"
        );
    }
}

#[tokio::test]
async fn responses_timeout_still_bounds_waiting_for_headers() {
    // Exercise both JSON transports, including the one that releases its body.
    let slow = post(|Json(_): Json<Value>| async { std::future::pending::<StatusCode>().await });
    let upstream = Router::new()
        .route("/v1/responses", slow.clone())
        .route("/v1/images/generations", slow);
    let mut config = timeout_config(upstream, false).await;
    config.providers[0].auxiliary_model_upstream = true;
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let checks = collected_requests()
        .into_iter()
        .map(|(path, body, _)| (path, body))
        .chain([
            ("/v1/responses", responses_request()),
            (
                "/v1/images/generations",
                json!({"model":"gpt-image-2","prompt":"square"}),
            ),
        ])
        .map(|(path, body)| {
            let send = send_timeout_request(&client, &gateway, path, body);
            async move {
                let response = send.await;
                assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{path}");
                let message = response.text().await.unwrap();
                assert!(
                    !message.contains("127.0.0.1") && !message.contains("/v1/"),
                    "{path}: {message}"
                );
            }
        });
    join_all(checks).await;
}

#[tokio::test]
async fn responses_timeout_preserves_the_total_deadline_for_non_streaming_json() {
    let upstream = Router::new().route(
        "/v1/images/generations",
        post(|Json(_): Json<Value>| async {
            let stream = async_stream::stream! {
                yield Ok::<_, std::convert::Infallible>("{");
                for _ in 0..6 {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    yield Ok(" ");
                }
                yield Ok("\"data\":[]}");
            };
            (
                [(header::CONTENT_TYPE, "application/json")],
                Body::from_stream(stream),
            )
        }),
    );
    let mut config = timeout_config(upstream, false).await;
    config.providers[0].auxiliary_model_upstream = true;
    let gateway = spawn_gateway_with_config(config).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/images/generations"))
        .bearer_auth("gateway-key")
        .json(&json!({"model":"gpt-image-2","prompt":"square"}))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let error = response.bytes().await.unwrap_err();
    assert!(!error.is_timeout(), "outer client guard fired: {error}");
}

async fn advance_route_clock(seconds: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn a_route_briefly_prefers_only_a_backup_that_finished() {
    const A: &str = "DeepSeek-V4-Flash";
    const B: &str = "panel-a";
    const C: &str = "judge";
    let phase = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (mode, log) = (phase.clone(), calls.clone());
    let upstream = Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| {
        let model = body["model"].as_str().unwrap();
        log.lock().unwrap().push(model.to_owned());
        let mode = mode.load(Ordering::SeqCst);
        let response = match (model, mode) {
            (A | B, 0 | 1) | (A, 4) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            (C, 3) => ([(header::CONTENT_TYPE, "text/event-stream")], "event: response.created\ndata: {\"type\":\"response.created\"}\n\n").into_response(),
            (A, 5) => StatusCode::BAD_REQUEST.into_response(),
            (A, 7) => ([(header::CONTENT_TYPE, "text/event-stream")], "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"code\":\"context_length_exceeded\",\"message\":\"too long\"}}\n\n").into_response(),
            (C, 0) | (B, 6) => ([(header::CONTENT_TYPE,"text/event-stream")],
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\nevent: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"interrupted\"}}}\n\n").into_response(),
            _ => ([(header::CONTENT_TYPE,"text/event-stream")],
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n").into_response(),
        };
        async { response }
    }));
    let mut config = failover_config(spawn_router(upstream).await);
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    config.failover_routes[0]
        .fallbacks
        .push("judge-custom".to_owned());
    config.failover_routes.push(FailoverRoute {
        source: "panel-b-custom".to_owned(),
        fallbacks: vec!["judge-custom".to_owned()],
        ..Default::default()
    });
    let gateway = spawn_gateway_with_config(config).await;
    let send = |n, model: &'static str| {
        phase.store(n, Ordering::SeqCst);
        failover_request(&gateway, model)
    };
    let model = "DeepSeek-V4-Flash-custom";
    assert!(send(0, model).await.contains("response.failed"));
    assert!(send(1, model).await.contains("response.completed")); // A,B,C; remembers C
    advance_route_clock(20).await;
    send(2, model).await; // past 10 seconds: still C
    send(2, "panel-b-custom").await;
    send(3, model).await; // remembered C fails before output: retry A now
    send(4, model).await; // A fails; B answers
    advance_route_clock(20).await;
    send(2, model).await; // B hit must not renew
    advance_route_clock(11).await;
    send(5, model).await; // original order; HTTP 400 does not train
    send(2, model).await;
    send(7, model).await; // stream-level input rejection: fallback only for this request
    send(2, model).await;
    send(4, model).await;
    assert!(send(6, model).await.contains("response.failed")); // do not replay partial B
    send(2, model).await; // do not keep B after its failure
    assert_eq!(
        *calls.lock().unwrap(),
        [
            A, B, C, A, B, C, C, "panel-b", C, A, A, B, B, A, B, A, A, B, A, A, B, B, A
        ]
    );
}

#[tokio::test]
async fn failover_never_learns_a_truncated_chat_or_message_stream() {
    for protocol in [
        ProviderProtocol::OpenAiChat,
        ProviderProtocol::AnthropicMessages,
    ] {
        let chat = protocol == ProviderProtocol::OpenAiChat;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let ups = Router::new().route(
            "/fixture",
            post(move |Json(body): Json<Value>| {
                let model = body["model"].as_str().unwrap().to_owned();
                let primary = model == "DeepSeek-V4-Flash";
                let mut seen = log.lock().unwrap();
                let first_backup = !seen.iter().any(|m| m == "panel-a");
                seen.push(model);
                let body = if chat {
                    let text = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
                    if first_backup {
                        text.to_owned()
                    } else {
                        format!("{text}data: [DONE]\n\n")
                    }
                } else {
                    let text = text_sse_with("partial");
                    if first_backup {
                        text.split("event: message_delta")
                            .next()
                            .unwrap()
                            .to_owned()
                    } else {
                        text
                    }
                };
                let response = if primary {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                } else {
                    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
                };
                async { response }
            }),
        );
        let mut config = failover_config(spawn_router(ups).await);
        config.providers[0].protocol = protocol;
        config.providers[0].api_path = "/fixture".to_owned();
        let gateway = spawn_gateway_with_config(config).await;
        let first = failover_request(&gateway, "DeepSeek-V4-Flash-custom").await;
        assert!(first.contains("partial"), "{first}");
        assert!(!first.contains("response.completed"), "{first}");
        assert!(first.contains("response.failed"), "{first}");
        for _ in 0..2 {
            assert!(
                failover_request(&gateway, "DeepSeek-V4-Flash-custom")
                    .await
                    .contains("response.completed")
            );
        }
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "DeepSeek-V4-Flash",
                "panel-a",
                "DeepSeek-V4-Flash",
                "panel-a",
                "panel-a"
            ]
        );
    }
}

#[tokio::test]
async fn failover_doubles_only_a_failed_recovery_and_caps_and_resets() {
    use std::sync::atomic::AtomicBool;
    const A: &str = "DeepSeek-V4-Flash";
    const B: &str = "panel-a";
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mode = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (log, signal, wait, hold, mode_for_upstream) = (
        calls.clone(),
        entered.clone(),
        release.clone(),
        gate.clone(),
        mode.clone(),
    );
    let ups = Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let (signal, wait) = (signal.clone(), wait.clone());
            let name = body["model"].as_str().unwrap().to_owned();
            log.lock().unwrap().push(name.clone());
            let block = name == A && hold.swap(false, Ordering::SeqCst);
            let mode = mode_for_upstream.load(Ordering::SeqCst);
            async move {
                if block {
                    signal.notify_one();
                    wait.notified().await;
                }
                match (name.as_str(), mode) {
                    (A, 2) => StatusCode::BAD_REQUEST.into_response(),
                    (A, 0 | 3) | (B, 3) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    _ => {
                        ([(header::CONTENT_TYPE, "text/event-stream")], text_sse()).into_response()
                    }
                }
            }
        }),
    );
    let gateway = spawn_gateway_with_config(failover_config(spawn_router(ups).await)).await;
    let send = || failover_request(&gateway, "DeepSeek-V4-Flash-custom");
    let took = || std::mem::take(&mut *calls.lock().unwrap());
    send().await;
    assert_eq!(took(), [A, B]); // 30 s
    advance_route_clock(20).await;
    send().await;
    assert_eq!(took(), [B]);
    advance_route_clock(11).await;
    gate.store(true, Ordering::SeqCst);
    let g = gateway.clone();
    let probe = tokio::spawn(async move { failover_request(&g, "DeepSeek-V4-Flash-custom").await });
    tokio::time::timeout(Duration::from_secs(8), entered.notified())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), join_all((0..3).map(|_| send())))
        .await
        .unwrap();
    release.notify_one();
    probe.await.unwrap();
    assert_eq!(took(), [A, B, B, B, B]); // one A sampled, peers used B, then probe's B succeeded
    for (advance, expected) in [
        (31, &[B][..]),
        (30, &[A, B]),
        (61, &[B]),
        (60, &[A, B]),
        (121, &[A, B]),
    ] {
        advance_route_clock(advance).await;
        send().await;
        assert_eq!(took(), expected);
    }
    advance_route_clock(121).await;
    mode.store(1, Ordering::SeqCst);
    send().await;
    assert_eq!(took(), [A]); // A's own ACK resets
    mode.store(0, Ordering::SeqCst);
    send().await;
    assert_eq!(took(), [A, B]);
    advance_route_clock(31).await;
    mode.store(2, Ordering::SeqCst);
    send().await;
    assert_eq!(took(), [A, B]); // 400: don't extend
    mode.store(3, Ordering::SeqCst);
    send().await;
    assert_eq!(took(), [A, B]); // failed B: don't extend
    mode.store(1, Ordering::SeqCst);
    send().await;
    assert_eq!(took(), [A]);
}

#[tokio::test]
async fn failover_late_preferred_failure_keeps_a_newer_confirmation() {
    let (entered, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (signal, gate, log) = (entered.clone(), release.clone(), calls.clone());
    let ups = Router::new().route("/fixture",post(move |Json(body): Json<Value>| {
        let (signal,gate) = (signal.clone(),gate.clone());
        let model = body["model"].as_str().unwrap().to_owned();
        let nth = { let mut log=log.lock().unwrap(); log.push(model.clone()); log.len() };
        async move {
            if model == "DeepSeek-V4-Flash" { return StatusCode::SERVICE_UNAVAILABLE.into_response(); }
            if nth == 3 {
                let stream = async_stream::stream! {
                    yield Ok::<_,std::convert::Infallible>("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n");
                    signal.notify_one(); gate.notified().await;
                    yield Ok("event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"late\"}}}\n\n");
                };
                return ([(header::CONTENT_TYPE,"text/event-stream")],Body::from_stream(stream)).into_response();
            }
            ([(header::CONTENT_TYPE,"text/event-stream")], "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n").into_response()
        }
    }));
    let mut config = failover_config(spawn_router(ups).await);
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/fixture".to_owned();
    // This test advances the route clock by 31 s while a request is open.
    // Keep the independent 30 s transport timeout out of that interval.
    config.request_timeout = Duration::from_secs(60);
    let gateway = spawn_gateway_with_config(config).await;
    let model = "DeepSeek-V4-Flash-custom";
    failover_request(&gateway, model).await;
    let mut body = responses_request();
    body["model"] = json!(model);
    let mut old = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&body)
        .send()
        .await
        .unwrap();
    // Upstream writing its first byte is not evidence that the gateway
    // already committed this attempt. Observe delivery before advancing.
    let mut prefix = Vec::new();
    tokio::time::timeout(Duration::from_secs(8), async {
        while !String::from_utf8_lossy(&prefix).contains("partial") {
            prefix.extend_from_slice(&old.chunk().await.unwrap().expect("early EOF"));
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(8), entered.notified())
        .await
        .unwrap();
    advance_route_clock(31).await;
    assert!(
        failover_request(&gateway, model)
            .await
            .contains("response.completed")
    );
    release.notify_one();
    let prior = old.text().await.unwrap();
    assert!(
        prior.contains("response.failed"),
        "unexpected late wire response: {prior}"
    );
    failover_request(&gateway, model).await;
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "DeepSeek-V4-Flash",
            "panel-a",
            "panel-a",
            "DeepSeek-V4-Flash",
            "panel-a",
            "panel-a"
        ]
    );
}

#[tokio::test]
async fn failover_late_backup_does_not_override_a_newer_primary_answer() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (started, unblock, seen) = (entered.clone(), release.clone(), calls.clone());
    let ups = Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let (started, unblock) = (started.clone(), unblock.clone());
            let name = body["model"].as_str().unwrap().to_owned();
            let (first, wait) = {
                let mut log = seen.lock().unwrap();
                log.push(name.clone());
                (log.len() == 1, log.len() == 2)
            };
            async move {
                if first {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                if name == "panel-a" && wait {
                    started.notify_one();
                    unblock.notified().await;
                }
                ([(header::CONTENT_TYPE, "text/event-stream")], text_sse()).into_response()
            }
        }),
    );
    let gateway = spawn_gateway_with_config(failover_config(spawn_router(ups).await)).await;
    let first = gateway.clone();
    let old =
        tokio::spawn(async move { failover_request(&first, "DeepSeek-V4-Flash-custom").await });
    tokio::time::timeout(Duration::from_secs(8), entered.notified())
        .await
        .unwrap();
    assert!(
        failover_request(&gateway, "DeepSeek-V4-Flash-custom")
            .await
            .contains("response.completed")
    );
    release.notify_one();
    assert!(old.await.unwrap().contains("response.completed"));
    tokio::time::timeout(
        Duration::from_secs(8),
        failover_request(&gateway, "DeepSeek-V4-Flash-custom"),
    )
    .await
    .unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "DeepSeek-V4-Flash",
            "panel-a",
            "DeepSeek-V4-Flash",
            "DeepSeek-V4-Flash"
        ]
    );
}

#[tokio::test]
async fn flat_failover_entries_work_for_minimax_chat_and_anthropic_messages() {
    // Exact wire IDs exported for slash-bearing MiniMax model IDs.
    let named_alias = "mixin-flat-v1-YXV0by90ZWFt";
    let anonymous = "removed/source-custom";
    let anonymous_alias = "mixin-flat-v1-cmVtb3ZlZC9zb3VyY2UtY3VzdG9t";
    let fallback = "panel-a-custom".to_owned();
    let (upstream_url, requests) = spawn_failover_upstream(StatusCode::NOT_FOUND).await;
    let mut config = failover_config(upstream_url);
    config.failover_routes = vec![
        FailoverRoute {
            id: Some("team".to_owned()),
            source: anonymous.to_owned(),
            fallbacks: vec![fallback.clone()],
        },
        FailoverRoute {
            id: None,
            source: anonymous.to_owned(),
            fallbacks: vec![fallback],
        },
    ];
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    for (path, model) in [
        ("chat/completions", named_alias),
        ("messages", anonymous),
        ("messages", anonymous_alias),
    ] {
        let response = client.post(format!("{gateway}/v1/{path}"))
            .bearer_auth("gateway-key")
            .json(&json!({"model":model,"max_tokens":100,"messages":[{"role":"user","content":"hello"}]}))
            .send().await.unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["model"],
            model,
            "{path}: {body}"
        );
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request["model"] == "panel-a"));
}

#[tokio::test]
async fn skips_removed_primary_and_fallback_models_for_named_and_legacy_routes() {
    let (upstream_url, requests) = spawn_failover_upstream(StatusCode::NOT_FOUND).await;
    let mut config = failover_config(upstream_url);
    config.providers[0]
        .cached_models
        .retain(|model| model.id != "DeepSeek-V4-Flash");
    config.providers[0]
        .selected_models
        .retain(|model| model != "DeepSeek-V4-Flash");
    config.failover_routes[0]
        .fallbacks
        .insert(0, "removed-custom".to_owned());
    let mut named = config.failover_routes[0].clone();
    named.id = Some("resilient".to_owned());
    config.failover_routes.push(named);
    let gateway_url = spawn_gateway_with_config(config).await;

    for model in [
        "auto/resilient",
        "mixin/fusion/resilient",
        "DeepSeek-V4-Flash-custom",
    ] {
        let mut request = responses_request();
        request["model"] = json!(model);
        let response = reqwest::Client::new()
            .post(format!("{gateway_url}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&request)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("answering with panel-a-custom"), "{body}");
        assert!(body.contains("response.completed"), "{body}");
    }

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "DeepSeek-V4-Flash-custom",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": "hello"}],
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["model"], "DeepSeek-V4-Flash-custom");

    let recorded = requests.lock().unwrap();
    let models: Vec<_> = recorded
        .iter()
        .map(|request| request["model"].clone())
        .collect();
    assert_eq!(models, vec![json!("panel-a"); 4]);
}

#[tokio::test]
async fn missing_primary_does_not_train_a_sticky_preference_from_a_backup_failure() {
    let (upstream_url, requests) = spawn_failover_upstream(StatusCode::SERVICE_UNAVAILABLE).await;
    let mut config = failover_config(upstream_url);
    config.failover_routes[0] = FailoverRoute {
        source: "removed-custom".to_owned(),
        fallbacks: vec![
            "DeepSeek-V4-Flash-custom".to_owned(),
            "panel-a-custom".to_owned(),
        ],
        ..Default::default()
    };
    let gateway = spawn_gateway_with_config(config).await;
    for _ in 0..2 {
        assert!(
            failover_request(&gateway, "removed-custom")
                .await
                .contains("response.completed")
        );
    }
    let recorded = requests.lock().unwrap();
    let models: Vec<_> = recorded
        .iter()
        .map(|request| request["model"].as_str().unwrap())
        .collect();
    assert_eq!(
        models,
        [
            "DeepSeek-V4-Flash",
            "panel-a",
            "DeepSeek-V4-Flash",
            "panel-a"
        ]
    );
}

#[tokio::test]
async fn explicit_title_model_is_not_replaced_by_a_delisted_route_backup() {
    let (upstream_url, requests) = spawn_failover_upstream(StatusCode::SERVICE_UNAVAILABLE).await;
    let mut config = failover_config(upstream_url);
    config.failover_routes[0].source = "removed-custom".to_owned();
    config.providers[0].codex_thread_title_model = Some("judge".to_owned());
    let gateway = spawn_gateway_with_config(config).await;
    assert!(
        failover_request(&gateway, "removed-custom")
            .await
            .contains("answering with panel-a-custom")
    );
    let mut request = responses_request();
    request["model"] = json!("removed-custom");
    let title = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .header(
            "x-codex-turn-metadata",
            r#"{"turn_trigger":"thread_title"}"#,
        )
        .json(&request)
        .send()
        .await
        .unwrap();
    let status = title.status();
    let body = title.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("failover_status"), "{body}");
    let recorded = requests.lock().unwrap();
    let models: Vec<_> = recorded
        .iter()
        .map(|request| request["model"].as_str().unwrap())
        .collect();
    assert_eq!(models, ["panel-a", "judge"]);
}

#[tokio::test]
async fn missing_terminal_slot_returns_its_ordinary_resolution_error() {
    let (upstream_url, requests) = spawn_failover_upstream(StatusCode::SERVICE_UNAVAILABLE).await;
    let mut config = failover_config(upstream_url);
    let primary = config.failover_routes[0].source.clone();
    config.failover_routes[0].fallbacks = vec!["removed-custom".to_owned()];
    config.failover_routes.push(FailoverRoute {
        id: Some("missing-ends".to_owned()),
        source: "gone-custom".to_owned(),
        fallbacks: vec![primary.clone(), "gone-too-custom".to_owned()],
    });
    let gateway_url = spawn_gateway_with_config(config).await;

    for (entry, missing) in [
        (primary.as_str(), "removed-custom"),
        ("auto/missing-ends", "gone-too-custom"),
    ] {
        let mut request = responses_request();
        request["model"] = json!(entry);
        let response = reqwest::Client::new()
            .post(format!("{gateway_url}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&request)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains(missing), "{body}");
    }
    let recorded = requests.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert!(
        recorded
            .iter()
            .all(|request| request["model"] == "DeepSeek-V4-Flash")
    );
}

#[tokio::test]
async fn fails_over_when_the_stream_reports_an_error_before_output() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_for_route = requests.clone();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |body: Body| {
            let requests = requests_for_route.clone();
            async move {
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let body = serde_json::from_slice::<Value>(&body).unwrap();
                let primary = body["model"] == "DeepSeek-V4-Flash";
                requests.lock().unwrap().push(body);
                let sse = if primary {
                    "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"usage limit reached\"}}\n\n".to_owned()
                } else {
                    text_sse()
                };
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(sse))
                    .unwrap()
            }
        }),
    );
    let upstream_url = spawn_router(upstream).await;
    let gateway_url = spawn_gateway_with_config(failover_config(upstream_url)).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&responses_request())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("answering with panel-a-custom"));
    assert!(body.contains("response.completed"));
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn returns_the_second_provider_413_without_a_third_attempt() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_for_route = attempts.clone();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |body: Body| {
            let attempts = attempts_for_route.clone();
            async move {
                let _ = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                attempts.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .status(StatusCode::PAYLOAD_TOO_LARGE)
                    .body(Body::from("still too large"))
                    .unwrap()
            }
        }),
    );
    let upstream_url = spawn_router(upstream).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let mut request = responses_request();
    request["input"].as_array_mut().unwrap().push(json!({
        "type":"message",
        "role":"user",
        "content":[{"type":"input_image","image_url":png_data_url(3000, 1500)}]
    }));

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(response.text().await.unwrap(), "still too large");
}

fn uncompressed_strip_data_url() -> String {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};

    // A narrow, uncompressed strip exceeds the normal long-edge budget. The
    // same bytes also shrink reliably when the provider requests a retry.
    let mut png = Vec::new();
    let pixels = vec![127; 1600 * 50];
    PngEncoder::new_with_quality(
        &mut png,
        CompressionType::Uncompressed,
        FilterType::default(),
    )
    .write_image(&pixels, 1600, 50, image::ColorType::L8.into())
    .unwrap();
    let data = base64::engine::general_purpose::STANDARD.encode(png);
    format!("data:image/png;base64,{data}")
}

#[tokio::test]
async fn original_detail_keeps_pixels_when_the_same_image_is_cached_at_default_detail() {
    let (gateway, requests, _, _home) = spawn_gateway_with_mock_official(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(10),
    )
    .await;
    let client = reqwest::Client::new();
    let url = uncompressed_strip_data_url();
    let original = json!({"type":"input_image","image_url":url,"detail":"original"});
    let ordinary = json!({"type":"input_image","image_url":url});
    let body = json!({
        "model":"gpt-5.5", "stream":true,
        "input":[{"type":"message","role":"user","content":[ordinary,original]}]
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
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0]["input"], captured[1]["input"]);
    let parts = &captured[0]["input"][0]["content"];
    assert_eq!(parts[1], original);
    assert_eq!(
        data_url_dimensions(parts[0]["image_url"].as_str().unwrap()),
        (1568, 49)
    );
}

#[tokio::test]
async fn payload_retry_only_shrinks_images_that_allow_it() {
    let url = uncompressed_strip_data_url();
    let (_, data) = url.split_once(',').unwrap();
    let original = json!({"type":"input_image","image_url":url,"detail":"original"});
    let ordinary = json!({"type":"input_image","image_url":url});
    let (upstream, requests) =
        spawn_compression_upstream(false, Some(StatusCode::PAYLOAD_TOO_LARGE)).await;
    let gateway = spawn_gateway(upstream).await;
    let client = reqwest::Client::new();
    let mut body = responses_request();
    for content in [json!([ordinary, original]), json!([original])] {
        body["input"] = json!([{"type":"message","role":"user","content":content}]);
        let response = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    // Only the mixed request can shrink. A retry of the original alone
    // would send exactly the bytes the provider just rejected.
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 3);
    for (index, sent) in captured.iter().enumerate() {
        let parts = sent["body"]["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), if index < 2 { 2 } else { 1 });
        let source = &parts.last().unwrap()["source"];
        assert_eq!(source["media_type"], "image/png");
        assert_eq!(source["data"], data);
        if index < 2 {
            assert_eq!(
                base64_png_dimensions(parts[0]["source"]["data"].as_str().unwrap()),
                [(1568, 49), (768, 24)][index]
            );
        }
    }
}

#[tokio::test]
async fn does_not_retry_a_provider_413_without_embedded_images() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_for_route = attempts.clone();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |body: Body| {
            let attempts = attempts_for_route.clone();
            async move {
                let _ = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                attempts.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .status(StatusCode::PAYLOAD_TOO_LARGE)
                    .body(Body::from("text request too large"))
                    .unwrap()
            }
        }),
    );
    let upstream_url = spawn_router(upstream).await;
    let gateway_url = spawn_gateway(upstream_url).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&responses_request())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn retries_native_anthropic_messages_after_a_provider_413() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let attempts_for_route = attempts.clone();
    let requests_for_route = requests.clone();
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |body: Body| {
            let attempts = attempts_for_route.clone();
            let requests = requests_for_route.clone();
            async move {
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                requests
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice::<Value>(&body).unwrap());
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Response::builder()
                        .status(StatusCode::PAYLOAD_TOO_LARGE)
                        .body(Body::from("request too large"))
                        .unwrap();
                }
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(text_sse()))
                    .unwrap()
            }
        }),
    );
    let upstream_url = spawn_router(upstream).await;
    let gateway_url = spawn_gateway(upstream_url).await;
    let image_url = png_data_url(3000, 1500);
    let image_data = image_url.split_once(";base64,").unwrap().1;
    let request = json!({
        "model":"DeepSeek-V4-Flash-custom",
        "max_tokens":1024,
        "stream":true,
        "messages":[{
            "role":"user",
            "content":[{
                "type":"image",
                "source":{"type":"base64","media_type":"image/png","data":image_data}
            }]
        }]
    });

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let recorded = requests.lock().unwrap();
    let source = &recorded[1]["messages"][0]["content"][0]["source"];
    assert_eq!(source["media_type"], "image/jpeg");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(source["data"].as_str().unwrap())
        .unwrap();
    let image = image::load_from_memory(&decoded).unwrap();
    assert_eq!((image.width(), image.height()), (768, 384));
}

#[tokio::test]
async fn retries_official_responses_after_a_413() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let attempts_for_route = attempts.clone();
    let requests_for_route = requests.clone();
    let official = Router::new().route(
        "/backend-api/codex/responses",
        post(move |headers: HeaderMap, body: Body| {
            let attempts = attempts_for_route.clone();
            let requests = requests_for_route.clone();
            async move {
                assert_eq!(headers["session-id"], "retry-session");
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                requests
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice::<Value>(&body).unwrap());
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Response::builder()
                        .status(StatusCode::PAYLOAD_TOO_LARGE)
                        .body(Body::from("official request too large"))
                        .unwrap();
                }
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(
                        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_official\",\"status\":\"completed\",\"model\":\"gpt-5.5\",\"output\":[]}}\n\n",
                    ))
                    .unwrap()
            }
        }),
    );
    let official_url = spawn_router(official).await;
    let (custom_url, _) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(custom_url);
    config.official_responses_url = format!("{official_url}/backend-api/codex/responses");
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
    request["model"] = json!("gpt-5.5");
    request["prompt_cache_key"] = json!("retry-key");
    request["input"].as_array_mut().unwrap().push(json!({
        "type":"message",
        "role":"user",
        "content":[{"type":"input_image","image_url":png_data_url(3000, 1500)}]
    }));

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("session_id", "retry-session")
        .json(&request)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let recorded = requests.lock().unwrap();
    assert!(
        recorded
            .iter()
            .all(|body| body["prompt_cache_key"] == "retry-key")
    );
    let image_url = recorded[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| {
            item.get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .find(|part| part["type"] == "input_image")
        .unwrap()["image_url"]
        .as_str()
        .unwrap();
    let (_, encoded) = image_url.split_once(";base64,").unwrap();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    let image = image::load_from_memory(&decoded).unwrap();
    assert_eq!((image.width(), image.height()), (768, 384));
}

#[tokio::test]
async fn replays_tool_images_as_markers_on_the_openai_chat_path() {
    let (upstream_url, requests) = spawn_mock_openai_chat().await;
    let mut config = test_config(upstream_url);
    configure_openai_chat(&mut config, "/chat/completions");
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let image = png_data_url(2000, 1000);
    let mut request = responses_request();
    request["input"].as_array_mut().unwrap().extend([
        json!({
            "type": "function_call",
            "call_id": "call_old_image",
            "name": "view_image",
            "arguments": "{}"
        }),
        json!({
            "type": "function_call_output",
            "call_id": "call_old_image",
            "output": [
                {"type":"input_text","text":"old screenshot"},
                {"type":"input_image","image_url":image}
            ]
        }),
        json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type":"output_text","text":"looked at it"}]
        }),
        json!({
            "type": "function_call",
            "call_id": "call_latest_image",
            "name": "view_image",
            "arguments": "{}"
        }),
        json!({
            "type": "function_call_output",
            "call_id": "call_latest_image",
            "output": [
                {"type":"input_text","text":"latest screenshot"},
                {"type":"input_image","image_url":image}
            ]
        }),
    ]);

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.unwrap();

    let upstream_request = requests.lock().unwrap()[0].clone();
    let messages = upstream_request["messages"].as_array().unwrap();
    let tool_indexes = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message["role"] == "tool")
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    assert_eq!(tool_indexes.len(), 2);
    // Chat Completions rejects images inside `tool` messages, so every tool
    // result must be plain text on this path.
    assert!(
        tool_indexes
            .iter()
            .all(|&index| messages[index]["content"].is_string()),
        "a tool message still carries structured content: {messages:?}"
    );

    let replayed = messages[tool_indexes[0]]["content"].as_str().unwrap();
    assert!(
        replayed.contains("old screenshot"),
        "tool text was dropped: {replayed}"
    );
    assert!(
        replayed.contains(TOOL_IMAGE_PLACEHOLDER),
        "omitted image was not marked: {replayed}"
    );

    let fresh_index = tool_indexes[1];
    let fresh = messages[fresh_index]["content"].as_str().unwrap();
    assert!(
        fresh.contains("latest screenshot"),
        "fresh tool text was dropped: {fresh}"
    );
    // The fresh image is handed over as the user message right after the tool run.
    let relocated = &messages[fresh_index + 1];
    assert_eq!(relocated["role"], "user");
    let parts = relocated["content"].as_array().unwrap();
    assert_eq!(parts[1]["type"], "image_url");
    assert_eq!(
        data_url_dimensions(parts[1]["image_url"]["url"].as_str().unwrap()),
        (1568, 784)
    );
}
