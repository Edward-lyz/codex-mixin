use super::*;

async fn post_history(gateway: &str, path: &str, session: Option<&str>, body: &Value) -> String {
    let mut request = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses{path}"))
        .bearer_auth("gateway-key");
    if let Some(session) = session {
        request = request.header("x-session-id", session);
    }
    let response = request.json(body).send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    text
}

fn message(text: &str) -> Value {
    json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
}

fn call(id: &str, name: &str) -> Value {
    json!({"type":"function_call","id":format!("fc_{name}"),"call_id":id,"name":name,"arguments":"{}"})
}

fn output(id: &str, text: &str) -> Value {
    json!({"type":"function_call_output","call_id":id,"output":text})
}

fn paired_id(body: &Value, name: &str, result: &str) -> String {
    let items = body["input"].as_array().unwrap();
    let call = items
        .iter()
        .find(|i| i["type"] == "function_call" && i["name"] == name)
        .unwrap();
    let id = call["call_id"].as_str().unwrap();
    let output = items
        .iter()
        .find(|i| i["type"] == "function_call_output" && i["output"] == result)
        .unwrap();
    assert_eq!(output["call_id"], id);
    assert!(
        !id.is_empty() && id.len() <= 64,
        "wire call_id was {} bytes",
        id.len()
    );
    assert!(
        id.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    );
    id.to_owned()
}

#[tokio::test]
async fn portable_call_ids_survive_gemini_checkpoint_and_switch_back() {
    let sig = base64::engine::general_purpose::STANDARD.encode([0xfb; 915]);
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let state = (seen.clone(), sig.clone());
    let app = Router::new().fallback(post(move |Json(body): Json<Value>| {
        let (seen, sig) = state.clone();
        async move {
            let first = { let mut reqs = seen.lock().unwrap(); reqs.push(body); reqs.len() == 1 };
            let part = if first {
                json!({"functionCall":{"id":"g123","name":"inspect","args":{}},"thoughtSignature":sig})
            } else { json!({"text":"resumed"}) };
            let data = json!({"candidates":[{"content":{"role":"model","parts":[part]},"finishReason":"STOP"}]});
            ([(header::CONTENT_TYPE,"text/event-stream")],format!("data: {data}\n\n"))
        }
    }));
    let mut gemini = ProviderPreset::Custom.create("gg", "fixture");
    gemini.base_url = spawn_router(app).await;
    gemini.api_path = "/v1beta/models/{model}:streamGenerateContent".into();
    gemini.protocol = ProviderProtocol::GoogleGemini;
    gemini.cached_models = vec![ProviderModel {
        id: "gemini-test".into(),
        ..Default::default()
    }];
    gemini.selected_models = vec!["gemini-test".into()];
    let (mut config, official, _, _home) = mock_official_gateway_config(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(5),
    )
    .await;
    let mut compatible = ProviderPreset::Custom.create("compatible", "fixture");
    compatible.base_url = config
        .official_responses_url
        .strip_suffix("/v1/responses")
        .unwrap()
        .into();
    compatible.protocol = ProviderProtocol::OpenAiResponses;
    compatible.api_path = "/v1/responses".into();
    compatible.cached_models = vec![ProviderModel {
        id: "fixture".into(),
        ..Default::default()
    }];
    compatible.selected_models = vec!["fixture".into()];
    config.providers.extend([gemini, compatible]);
    config.context.enabled = true;
    let db = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &db.path().join("context.db")).await;
    let opening = message("inspect the fixture");
    let session = Some("gemini-call-id-context");
    let stream = post_history(&gateway,"",session,&json!({"model":"gemini-test-gg","stream":true,"input":[opening],
        "tools":[{"type":"function","name":"inspect","parameters":{"type":"object","properties":{}}}]})).await;
    let item = stream
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .find(|v| v["type"] == "response.output_item.done" && v["item"]["type"] == "function_call")
        .expect("Gemini tool call")["item"]
        .clone();
    let signed = item["call_id"].as_str().unwrap();
    assert_eq!(signed.len(), 1235);
    let history = json!([
        opening,
        item,
        output(signed, "fixture-result"),
        message("switch models")
    ]);
    post_history(
        &gateway,
        "",
        None,
        &json!({"model":"fixture-compatible","stream":true,"input":history}),
    )
    .await;
    {
        let log = official.lock().unwrap();
        let wire = log.last().unwrap();
        paired_id(wire, "inspect", "fixture-result");
        assert!(!wire.to_string().contains("_ts_gemini_"));
    }
    let mut reused = history.clone();
    let unrelated = "provider_ts_gemini_QQ";
    reused[1]["call_id"] = json!(unrelated);
    reused[2]["call_id"] = json!(unrelated);
    post_history(
        &gateway,
        "",
        None,
        &json!({"model":"fixture-compatible","stream":true,"input":reused}),
    )
    .await;
    {
        let log = official.lock().unwrap();
        let wire = log.last().unwrap();
        assert_eq!(wire["input"][1]["call_id"], unrelated);
        assert_eq!(wire["input"][2]["call_id"], unrelated);
    }
    let mut legacy = history.clone();
    legacy[1].as_object_mut().unwrap().remove("id");
    post_history(
        &gateway,
        "/compact",
        None,
        &json!({"model":"gpt-5.5","input":legacy}),
    )
    .await;
    {
        let log = official.lock().unwrap();
        paired_id(log.last().unwrap(), "inspect", "fixture-result");
    }
    let cp = post_history(
        &gateway,
        "/compact",
        session,
        &json!({"model":"gemini-test-gg","input":history}),
    )
    .await;
    let checkpoint = serde_json::from_str::<Value>(&cp).unwrap()["output"][0].clone();
    assert_eq!(checkpoint["type"], "compaction");
    let mut turn = json!({"model":"gpt-5.5","stream":true,"input":[checkpoint,message("continue from checkpoint")]});
    let answer = post_history(&gateway, "", session, &turn).await;
    assert!(answer.contains("response.completed"), "{answer}");
    {
        let requests = official.lock().unwrap();
        let sent = requests.last().unwrap();
        paired_id(sent, "inspect", "fixture-result");
        assert!(!sent.to_string().contains("_ts_gemini_"));
        assert!(!sent.to_string().contains(&sig));
    }
    turn["model"] = json!("gemini-test-gg");
    let resumed = post_history(&gateway, "", session, &turn).await;
    assert!(resumed.contains("resumed"), "{resumed}");
    let requests = seen.lock().unwrap();
    let parts: Vec<_> = requests.last().unwrap()["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| c["parts"].as_array().unwrap())
        .collect();
    let replay = parts
        .iter()
        .find(|p| p["functionCall"]["id"] == "g123")
        .expect("original Gemini ID");
    assert_eq!(replay["thoughtSignature"], sig);
    assert!(parts.iter().any(|p| p["functionResponse"]["id"] == "g123"));
}

#[tokio::test]
async fn portable_call_ids_preserve_pairs_and_avoid_collisions_across_http_ws_and_compact() {
    let (gateway, seen, connections, _home) = spawn_gateway_with_mock_official(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(5),
    )
    .await;
    let long = "x".repeat(1234);
    let (a, b) = (format!("{long}a"), format!("{long}b"));
    let exact = "x".repeat(64);
    let mut native = call(&a, "first");
    native["thoughtSignature"] = json!("native-signature");
    let mut input = vec![
        message("parallel tools"),
        native,
        call(&b, "second"),
        call(&exact, "exact"),
        output(&b, "B"),
        output(&a, "A"),
        output(&exact, "X"),
    ];
    let mut body = json!({"model":"gpt-5.5","stream":true,"input":input});
    post_history(&gateway, "", None, &body).await;
    let first = seen.lock().unwrap().last().unwrap().clone();
    let reserved = paired_id(&first, "first", "A");
    assert_ne!(paired_id(&first, "second", "B"), reserved);
    assert_eq!(paired_id(&first, "exact", "X"), exact);
    assert_eq!(first["input"][1]["id"], "fc_first");
    assert!(!first.to_string().contains("native-signature"));
    // A genuine short ID equal to the first candidate takes precedence even
    // when it appears later in the transcript.
    input.push(call(&reserved, "native"));
    input.push(output(&reserved, "N"));
    body["input"] = json!(input);
    post_history(&gateway, "", None, &body).await;
    let http = seen.lock().unwrap().last().unwrap().clone();
    let alternative = paired_id(&http, "first", "A");
    assert_ne!(alternative, reserved);
    assert_eq!(paired_id(&http, "native", "N"), reserved);
    assert_eq!(
        paired_id(&http, "second", "B"),
        paired_id(&first, "second", "B")
    );

    body["stream"] = json!(false);
    post_history(&gateway, "/compact", None, &body).await;
    let compact = seen.lock().unwrap().last().unwrap().clone();
    assert_eq!(compact["input"], http["input"]);
    body["type"] = json!("response.create");
    body.as_object_mut().unwrap().remove("stream");
    let uri = format!("{}/v1/responses", gateway.replacen("http://", "ws://", 1));
    let mut request = uri.into_client_request().unwrap();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    socket
        .send(WsMessage::Text(body.to_string().into()))
        .await
        .unwrap();
    let frames = websocket_response_frames(&mut socket).await;
    assert!(
        frames.last().unwrap().contains("response.completed"),
        "{frames:?}"
    );
    assert_eq!(seen.lock().unwrap().last().unwrap()["input"], http["input"]);
    let terminal: Value = serde_json::from_str(frames.last().unwrap()).unwrap();
    let previous = &terminal["response"]["id"];
    // A new *actual* ID can claim an alias already used in the socket's
    // previous prefix. A full replay on the same socket can reassign it.
    let delta = json!({"type":"response.create","model":"gpt-5.5","previous_response_id":previous,
        "input":[call(&alternative,"later"),output(&alternative,"L")]});
    socket
        .send(WsMessage::Text(delta.to_string().into()))
        .await
        .unwrap();
    let frames = websocket_response_frames(&mut socket).await;
    assert!(
        frames.last().unwrap().contains("response.completed"),
        "{frames:?}"
    );
    let replay = seen.lock().unwrap().last().unwrap().clone();
    assert!(replay.get("previous_response_id").is_none());
    assert_eq!(paired_id(&replay, "native", "N"), reserved);
    assert_eq!(paired_id(&replay, "later", "L"), alternative);
    assert_ne!(paired_id(&replay, "first", "A"), alternative);
    assert_eq!(connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn portable_call_ids_preserve_ids_issued_by_the_compatible_provider() {
    let owned = [
        String::from("provider_ts_gemini_QQ"),
        format!("provider_ts_gemini_{}", "Q".repeat(96)),
        "provider-assigned-".repeat(8),
    ];
    let signed_looking = owned[0].clone();
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let state = (requests.clone(), owned.clone());
    let app = Router::new().fallback(post(move |Json(body):Json<Value>| {
        let (seen,owned) = state.clone();
        async move {
            let first = { let mut seen=seen.lock().unwrap(); seen.push(body.clone()); seen.len()==1 };
            let calls: Vec<_> = if first { owned.iter().enumerate().map(|(i,id)| {
                let mut item=call(id,&format!("native_{i}")); item["status"]=json!("completed"); item
            }).collect() } else { vec![] };
            let output=if first { calls.clone() } else { vec![json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"native results accepted"}]})] };
            if !first && body["input"].as_array().unwrap().iter().filter(|i| i["type"]=="function_call_output")
                .any(|i| !owned.iter().any(|id| i["call_id"].as_str()==Some(id))) {
                return (StatusCode::BAD_REQUEST,"unmatched native tool result").into_response();
            }
            let response=json!({"id":"resp_provider","object":"response","status":"completed","model":"fixture","output":output});
            let mut frames=String::new();
            for (index,item) in calls.iter().enumerate() { frames.push_str(&format!("event: response.output_item.done\ndata: {}\n\n",json!({"type":"response.output_item.done","output_index":index,"item":item}))); }
            frames.push_str(&format!("event: response.completed\ndata: {}\n\n",json!({"type":"response.completed","response":response})));
            ([(header::CONTENT_TYPE,"text/event-stream")],frames).into_response()
        }
    }));
    let mut config = test_config(spawn_router(app).await);
    let provider = &mut config.providers[0];
    provider.protocol = ProviderProtocol::OpenAiResponses;
    provider.api_path = "/v1/responses".into();
    let gateway = spawn_gateway_with_config(config).await;
    let initial = message("ask this provider to call three tools");
    let model = "DeepSeek-V4-Flash-custom";
    let stream = post_history(
        &gateway,
        "",
        None,
        &json!({"model":model,"stream":true,"input":[initial]}),
    )
    .await;
    let mut calls: Vec<Value> = stream
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .filter(|v| v["type"] == "response.output_item.done")
        .map(|v| v["item"].clone())
        .collect();
    assert_eq!(calls.len(), 3);
    // Clients may omit the optional Responses item ID; call_id is still the
    // provider's actual reference. A copied or mismatched item ID is not proof.
    calls[0].as_object_mut().unwrap().remove("id");
    let mut input = vec![initial];
    input.extend(calls.clone());
    for item in &calls {
        input.push(output(item["call_id"].as_str().unwrap(), "done"));
    }
    let reply = post_history(
        &gateway,
        "",
        None,
        &json!({"model":model,"stream":true,"input":input}),
    )
    .await;
    assert!(reply.contains("response.completed"), "{reply}");
    {
        let seen = requests.lock().unwrap();
        assert_eq!(seen[1]["input"], json!(input));
    }
    // There is no call item available to prove origin for an incremental result.
    post_history(
        &gateway,
        "",
        None,
        &json!({"model":model,"stream":true,"previous_response_id":"resp_provider",
        "input":[output(&signed_looking,"out only")]}),
    )
    .await;
    let seen = requests.lock().unwrap();
    assert_eq!(seen[2]["input"][0]["call_id"], signed_looking);
    assert_eq!(seen[2]["previous_response_id"], "resp_provider");
}
