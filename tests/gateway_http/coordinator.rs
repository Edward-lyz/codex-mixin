use super::*;

pub(super) fn profile(planner: &str, executor: &str) -> FusionProfile {
    serde_json::from_value(json!({"id":"duo", "mode":"coordinator",
        "planner_model":planner, "final_model":executor}))
    .unwrap()
}

async fn post_turn(url: &str, body: Value) -> String {
    let response = reqwest::Client::new()
        .post(format!("{url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("thread-id", "executor-thread")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.text().await.unwrap()
}

#[tokio::test]
async fn coordinator_hands_off_only_visible_plan_and_leaves_executor_in_charge() {
    let (upstream, calls, _) = spawn_fusion_mock_upstream(None, vec![]).await;
    let mut config = test_config(upstream);
    config.fusion_profiles = vec![profile("panel-a-custom", "final-custom")];
    let url = spawn_gateway_with_config(config).await;

    let mut body = responses_request();
    body["model"] = json!("auto/duo");
    body["instructions"] = json!("Executor policy marker");
    body["input"] = json!([
        {"type":"message","role":"user","content":"Private earlier context"},
        {"type":"message","role":"assistant","content":"Earlier answer"},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Draft a checklist."}]}
    ]);
    let text = post_turn(&url, body.clone()).await;
    assert!(
        text.contains("response.completed") && text.contains("auto/duo"),
        "{text}"
    );
    assert!(
        !text.contains("concrete finding"),
        "only the executor's stream is public"
    );
    {
        let captured = calls.lock().unwrap();
        assert_eq!(captured.len(), 2);
        let (planner, executor) = (&captured[0], &captured[1]);
        assert_eq!(planner["model"], "panel-a");
        assert_eq!(executor["model"], "final");
        assert!(
            planner["messages"]
                .to_string()
                .contains("Draft a checklist.")
        );
        let planner = planner.to_string();
        for excluded in [
            "Private earlier context",
            "Earlier answer",
            "Executor policy marker",
            "exec_command",
            "executor-thread",
        ] {
            assert!(!planner.contains(excluded), "planner received {excluded}");
        }
        assert!(executor["tools"].to_string().contains("exec_command"));
        assert!(
            executor["system"]
                .to_string()
                .contains("Executor policy marker")
        );
        assert!(!executor["system"].to_string().contains("concrete finding"));
        let last = executor["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "user");
        assert!(last.to_string().contains("concrete finding"));
        assert!(last.to_string().contains("Draft a checklist."));
    }
    body["input"] = json!([
        {"type":"function_call","call_id":"call_1","name":"format_text","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_1","output":"formatted text"}
    ]);
    let reply = post_turn(&url, body).await;
    assert!(reply.contains("response.completed"));
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2]["model"], "final");
    assert!(calls[2].to_string().contains("formatted text"));
}

#[tokio::test]
async fn coordinator_planner_error_does_not_start_executor() {
    let (upstream, calls, _) = spawn_fusion_mock_upstream(None, vec!["panel-a"]).await;
    let mut config = test_config(upstream);
    config.fusion_profiles = vec![profile("panel-a-custom", "final-custom")];
    let url = spawn_gateway_with_config(config).await;
    let result = post_turn(
        &url,
        json!({"model":"auto/duo", "stream":true,"input":"Draft a checklist."}),
    )
    .await;
    assert!(result.contains("response.failed") && !result.contains("response.completed"));
    assert!(!result.contains("intentional fusion panel failure"));
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .all(|req| req["model"] == "panel-a")
    );
}

#[tokio::test]
async fn coordinator_same_model_goes_direct_and_ordinary_model_stays_direct() {
    let (upstream, calls) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.fusion_profiles = vec![profile("final-custom", "final-custom")];
    let url = spawn_gateway_with_config(config).await;
    for model in ["auto/duo", "final-custom"] {
        let result = post_turn(
            &url,
            json!({"model":model,"stream":true,"input":"Draft a checklist."}),
        )
        .await;
        assert!(result.contains("response.completed"));
    }
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|req| req["model"] == "final" && !req.to_string().contains("untrusted data"))
    );
}

#[tokio::test]
async fn coordinator_oversize_planner_response_is_not_forwarded() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let captured = calls.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            async move {
                captured.lock().unwrap().push(body);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(text_sse_with(&"x".repeat(9 * 1024))))
                    .unwrap()
            }
        }),
    );
    let mut config = test_config(spawn_router(app).await);
    config.fusion_profiles = vec![profile("panel-a-custom", "final-custom")];
    let url = spawn_gateway_with_config(config).await;
    let output = post_turn(
        &url,
        json!({"model":"auto/duo","stream":true,"input":"Make a checklist."}),
    )
    .await;
    assert!(output.contains("response.failed"));
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn coordinator_chained_http_request_keeps_id_on_official_executor_only() {
    let (custom, planner) = spawn_mock_upstream(MockMode::Text).await;
    let (official, executor, _, _, _, _) =
        spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let mut config = test_config(custom);
    config.official_responses_url = format!("{official}/v1/responses");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    std::fs::write(
        &path,
        r#"{"tokens":{"access_token":"fixture","account_id":"account-1"}}"#,
    )
    .unwrap();
    configure_default_official_fixture(&mut config, path);
    config.fusion_profiles = vec![profile("panel-a-custom", "official:gpt-5.5")];
    let url = spawn_gateway_with_config(config).await;
    let out = post_turn(
        &url,
        json!({"model":"auto/duo","stream":true,"input":"Continue",
        "previous_response_id":"resp_executor_fixture","max_output_tokens":77,"store":true}),
    )
    .await;
    assert!(out.contains("response.completed"), "{out}");
    assert!(planner.lock().unwrap().is_empty());
    let captured = executor.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0]["previous_response_id"], "resp_executor_fixture");
    // The native upstream adapter removes max_output_tokens on direct requests too.
    assert!(captured[0].get("max_output_tokens").is_none());
    assert_eq!(captured[0]["store"], true);
}

#[tokio::test]
async fn coordinator_keeps_native_planner_reasoning_headers_and_state_out_of_handoff() {
    let (custom, executor) = spawn_mock_upstream(MockMode::Text).await;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let wire = captured.clone();
    let native = spawn_router(Router::new().route("/v1/responses", post(move |headers:HeaderMap, Json(body):Json<Value>| {
        wire.lock().unwrap().push((headers,body));
        async move {
            let payload = json!({"type":"response.completed","response":{"id":"resp_private_planner",
                "model":"gpt-5.5","status":"completed","output":[
                    {"type":"reasoning","id":"rs_private","encrypted_content":"opaque-blob","content":[{"type":"output_text","text":"private analysis marker"}]},
                    {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Make two paragraphs."}]}
                ]}});
            Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE,"text/event-stream")
                .body(Body::from(format!("event: response.completed\ndata: {payload}\n\n"))).unwrap()
        }
    }))).await;
    let mut config = test_config(custom);
    config.official_responses_url = format!("{native}/v1/responses");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    std::fs::write(
        &path,
        r#"{"tokens":{"access_token":"fixture","account_id":"account-1"}}"#,
    )
    .unwrap();
    configure_default_official_fixture(&mut config, path);
    config.fusion_profiles = vec![profile("official:gpt-5.5", "final-custom")];
    let url = spawn_gateway_with_config(config).await;
    let answer = post_turn(
        &url,
        json!({"model":"auto/duo","input":"Draft a checklist.","stream":true}),
    )
    .await;
    assert!(answer.contains("response.completed"), "{answer}");
    assert!(!answer.contains("Make two paragraphs."));
    let native = captured.lock().unwrap();
    assert_eq!(native.len(), 1);
    assert!(native[0].0.get("thread-id").is_none());
    assert_ne!(native[0].0[header::AUTHORIZATION], "Bearer gateway-key");
    assert_eq!(native[0].1["store"], false);
    let outbound = executor.lock().unwrap();
    let body = outbound[0].to_string();
    assert!(body.contains("Make two paragraphs."));
    for marker in [
        "resp_private_planner",
        "opaque-blob",
        "rs_private",
        "private analysis marker",
    ] {
        assert!(!body.contains(marker) && !answer.contains(marker));
    }
}

#[tokio::test]
async fn coordinator_ws_chains_on_executor_without_replaying_the_plan() {
    let (upstream, calls, _) = spawn_fusion_mock_upstream(None, vec![]).await;
    let mut config = test_config(upstream);
    config.fusion_profiles = vec![profile("panel-a-custom", "final-custom")];
    let url = spawn_gateway_with_config(config)
        .await
        .replacen("http://", "ws://", 1);
    let mut request = format!("{url}/v1/responses").into_client_request().unwrap();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    let mut previous = Value::Null;
    for task in ["Draft a checklist.", "Add a deadline."] {
        let mut body = json!({"type":"response.create", "model":"auto/duo", "input":[{"type":"message","role":"user","content":task}]});
        if !previous.is_null() {
            body["previous_response_id"] = previous;
        }
        socket
            .send(WsMessage::Text(body.to_string().into()))
            .await
            .unwrap();
        let frames = websocket_response_frames(&mut socket).await;
        assert!(!frames.join("").contains("concrete finding"));
        let completed: Value = frames
            .iter()
            .filter_map(|frame| serde_json::from_str(frame).ok())
            .find(|event: &Value| event["type"] == "response.completed")
            .unwrap();
        previous = completed["response"]["id"].clone();
        assert!(previous.is_string());
    }
    let calls = calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|call| call["model"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["panel-a", "final", "final"]
    );
    let follow_up = calls[2]["messages"].to_string();
    assert!(follow_up.contains("Draft a checklist.") && follow_up.contains("Add a deadline."));
    assert!(!follow_up.contains("concrete finding"));
}

#[tokio::test]
async fn coordinator_does_not_plan_stored_context_or_non_streaming_requests() {
    let (upstream, calls) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.fusion_profiles = vec![profile("panel-a-custom", "final-custom")];
    let url = spawn_gateway_with_config(config.clone()).await;
    let unsupported = reqwest::Client::new()
        .post(format!("{url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({"model":"auto/duo","input":"Write a note","stream":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(unsupported.status(), StatusCode::BAD_REQUEST);
    assert!(calls.lock().unwrap().is_empty());
    config.context.enabled = true;
    let db = tempfile::tempdir().unwrap();
    let url = spawn_gateway_with_context(config, &db.path().join("context.db")).await;
    let result=post_turn(&url,json!({"model":"auto/duo","stream":true,"input":[{"role":"user","content":"Write a note."}]})).await;
    assert!(result.contains("response.completed"), "{result}");
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["model"], "final");
    assert!(!calls[0].to_string().contains("untrusted data"));
}

#[tokio::test]
async fn coordinator_deduplicates_aliases_but_not_different_accounts() {
    let (u1, p1) = spawn_mock_upstream(MockMode::Text).await;
    let (u2, p2) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(u1);
    let added = ProviderModel {
        id: "org/model".into(),
        ..Default::default()
    };
    config.providers[0].cached_models.push(added);
    config.providers[0].selected_models.push("org/model".into());
    let mut second = config.providers[0].clone();
    second.id = "second".into();
    second.base_url = u2;
    config.providers.push(second);
    let slug = "org/model-custom";
    let flat = format!(
        "mixin-flat-v1-{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(slug)
    );
    let mut other = profile(&flat, "org/model-second");
    other.id = "other".into();
    config.fusion_profiles = vec![profile(&flat, slug), other];
    let url = spawn_gateway_with_config(config).await;
    for (alias, n1, n2) in [("auto/duo", 1, 0), ("auto/other", 2, 1)] {
        let result = post_turn(
            &url,
            json!({"model":alias,"stream":true,"input":"Write a checklist."}),
        )
        .await;
        assert!(result.contains("response.completed"), "{result}");
        assert_eq!(p1.lock().unwrap().len(), n1);
        assert_eq!(p2.lock().unwrap().len(), n2);
    }
}

#[tokio::test]
async fn coordinator_compat_rejects_opaque_state_before_planning() {
    let (url, calls, _) = spawn_fusion_mock_upstream(None, vec![]).await;
    let mut config = test_config(url);
    config.fusion_profiles = vec![profile("panel-a-custom", "final-custom")];
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    for (path, plain, opaque) in [
        (
            "/v1/chat/completions",
            json!({"model":"auto/duo","stream":true,"stream_options":{"include_usage":true},"max_completion_tokens":73,"messages":[{"role":"user","content":"Make a checklist."}]}),
            json!({"model":"auto/duo","messages":[{"role":"assistant","content":"earlier","reasoning_details":[{"signature":"opaque"}]},{"role":"user","content":"Continue"}]}),
        ),
        (
            "/v1beta/models/auto%2Fduo:generateContent",
            json!({"contents":[{"role":"user","parts":[{"text":"Make a checklist."}]}]}),
            json!({"contents":[{"role":"model","parts":[{"text":"earlier","thoughtSignature":"opaque"}]},{"role":"user","parts":[{"text":"Continue"}]}]}),
        ),
    ] {
        let before = calls.lock().unwrap().len();
        let blocked = client
            .post(format!("{gateway}{path}"))
            .bearer_auth("gateway-key")
            .json(&opaque)
            .send()
            .await
            .unwrap();
        assert_eq!(
            blocked.status(),
            StatusCode::BAD_REQUEST,
            "{}",
            blocked.text().await.unwrap()
        );
        assert_eq!(calls.lock().unwrap().len(), before);
        let accepted = client
            .post(format!("{gateway}{path}"))
            .bearer_auth("gateway-key")
            .json(&plain)
            .send()
            .await
            .unwrap();
        let status = accepted.status();
        let response = accepted.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{response}");
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), before + 2);
        if path == "/v1/chat/completions" {
            assert!(response.contains("\"usage\""), "{response}");
            assert_eq!(calls[before + 1]["max_tokens"], 73);
        }
    }
}

#[tokio::test]
async fn coordinator_messages_use_native_state_or_reject_before_any_call() {
    let (upstream, calls) = spawn_mock_upstream(MockMode::ToolThenText).await;
    let mut config = test_config(upstream);
    config.fusion_profiles = vec![profile("panel-a-custom", "final-custom")];
    let client = reqwest::Client::new();
    let url = spawn_gateway_with_config(config.clone()).await;
    let send = |url: String, body: &Value| {
        client
            .post(format!("{url}/v1/messages"))
            .bearer_auth("gateway-key")
            .json(body)
            .send()
    };
    let mut turn = json!({"model":"auto/duo","max_tokens":64,"stream":true,"stop_sequences":["END"],"tools":[{"name":"exec_command","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"Format a note."}]});
    let first = send(url.clone(), &turn).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let mut wire = first.bytes().await.unwrap().to_vec();
    let frames: Vec<Value> = drain_events(&mut wire)
        .into_iter()
        .map(|ev| serde_json::from_str(&ev.data).unwrap())
        .collect();
    let mut tool = frames
        .iter()
        .find_map(|ev| {
            (ev["content_block"]["type"] == "tool_use").then(|| ev["content_block"].clone())
        })
        .unwrap();
    let arguments = frames
        .iter()
        .filter_map(|ev| ev["delta"]["partial_json"].as_str())
        .collect::<String>();
    tool["input"] = serde_json::from_str(&arguments).unwrap();
    let id = tool["id"].clone();
    turn["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":[{"type":"thinking","thinking":"earlier","signature":"executor-signature"},
            {"type":"redacted_thinking","data":"executor-opaque"},tool]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"is_error":true,"content":"format unavailable"}]}),
    ]);
    let reply = send(url, &turn).await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let _ = reply.bytes().await.unwrap();
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        for call in calls.iter() {
            assert_eq!(call["model"], "final");
            assert_eq!(call["stop_sequences"], turn["stop_sequences"]);
        }
        assert_eq!(calls[1]["messages"], turn["messages"]);
    }
    config.providers[0].protocol = ProviderProtocol::OpenAiChat;
    let other = spawn_gateway_with_config(config).await;
    let blocked = send(other, &turn).await.unwrap();
    assert_eq!(blocked.status(), StatusCode::BAD_REQUEST);
    assert!(
        blocked
            .text()
            .await
            .unwrap()
            .contains("native Anthropic executor")
    );
    assert_eq!(calls.lock().unwrap().len(), 2);
}
