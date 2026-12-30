use super::*;

const MARKER: &str = "::browser-complete{title=\"Checked sample page\"}";
const ANSWER: &str = "\n\nThe sample value is 7.";
const COMPLETION_RULE: &str = concat!(
    "Completion is a standalone assistant commentary message containing only ",
    "`::browser-complete{title=\"<headline>\"}`. Never put it in a tool call or final reply."
);
const CONTINUE_ROW: &str = "| A non-CUA tool, final reply, or chat question | Finish required tab marking, emit completion, then take that action in the same response. |";

fn declaration() -> String {
    format!("Local read-only fixture.\n\n{COMPLETION_RULE}\n\n{CONTINUE_ROW}")
}

fn browser_request() -> Value {
    let mut request = responses_request();
    request["tools"] = json!([
        {"type":"namespace","name":"mcp__cua_repl","description":"Tools in the mcp__cua_repl namespace.","tools":[
            {"type":"function","name":"js","description":declaration(),
             "parameters":{"type":"object","properties":{"code":{"type":"string"}}}}
        ]},
        {"type":"function","name":"next_step","parameters":{"type":"object","properties":{}}}
    ]);
    request["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Read the sample."}]},
        {"type":"function_call","namespace":"mcp__cua_repl","name":"js","call_id":"call_fixture",
            "arguments":"{\"code\":\"fixture-only\"}","status":"completed"},
        {"type":"function_call_output","call_id":"call_fixture","output":[{"type":"input_text","text":"fixture-ok"}]}
    ]);
    request
}

#[derive(Default)]
struct FixtureTail {
    extra_usage: Option<u64>,
    late_error: bool,
    omit_stop: bool,
}

async fn browser_fixture(
    request: Value,
    blocks: &[&[&str]],
    stop_reason: &str,
    outgoing_tool: bool,
) -> Value {
    browser_fixture_with_tail(
        request,
        blocks,
        stop_reason,
        outgoing_tool,
        FixtureTail::default(),
    )
    .await
}

async fn browser_fixture_with_tail(
    request: Value,
    blocks: &[&[&str]],
    stop_reason: &str,
    outgoing_tool: bool,
    tail: FixtureTail,
) -> Value {
    let mock_calls = Arc::new(AtomicUsize::new(0));
    let sse = browser_sse(blocks, stop_reason, outgoing_tool, &tail);
    let calls = mock_calls.clone();
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post(move |Json(_): Json<Value>| {
            let sse = sse.clone();
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                ([(header::CONTENT_TYPE, "text/event-stream")], sse)
            }
        }),
    ))
    .await;
    let gateway = spawn_gateway(upstream).await;
    let stream = request["stream"] == true;
    let reply = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    if tail.late_error && !stream {
        assert_eq!(reply.status(), StatusCode::BAD_GATEWAY);
        let result = reply.json::<Value>().await.unwrap();
        assert!(
            result.to_string().contains("late fixture error"),
            "{result}"
        );
        assert_eq!(mock_calls.load(Ordering::SeqCst), 1);
        return result;
    }
    assert_eq!(reply.status(), StatusCode::OK);
    let result = if stream {
        response_from_stream(reply.bytes().await.unwrap().to_vec())
    } else {
        reply.json::<Value>().await.unwrap()
    };
    assert_eq!(mock_calls.load(Ordering::SeqCst), 1);
    if tail.late_error {
        assert_eq!(result["status"], "failed");
        assert_eq!(result["error"]["message"], "late fixture error");
    } else {
        assert_eq!(
            result["usage"]["total_tokens"],
            8 + tail.extra_usage.unwrap_or(4)
        );
    }
    result
}

fn browser_sse(
    blocks: &[&[&str]],
    stop_reason: &str,
    outgoing_tool: bool,
    tail: &FixtureTail,
) -> String {
    let mut frames = vec![
        json!({"type":"message_start","message":{"id":"fixture","model":"DeepSeek-V4-Flash","role":"assistant","content":[],"usage":{"input_tokens":8,"output_tokens":0}}}),
    ];
    for (index, block) in blocks.iter().enumerate() {
        frames.push(json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}));
        for delta in *block {
            frames.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":delta}}));
        }
        frames.push(json!({"type":"content_block_stop","index":index}));
    }
    if outgoing_tool {
        let index = blocks.len();
        frames.push(json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":"call_next","name":"next_step","input":{}}}));
        frames.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":"{}"}}));
        frames.push(json!({"type":"content_block_stop","index":index}));
    }
    frames.push(json!({"type":"message_delta","delta":{"stop_reason":stop_reason},"usage":{"output_tokens":4}}));
    if let Some(output_tokens) = tail.extra_usage {
        frames.push(
            json!({"type":"message_delta","delta":{},"usage":{"output_tokens":output_tokens}}),
        );
    }
    if tail.late_error {
        frames.push(
            json!({"type":"error","error":{"type":"api_error","message":"late fixture error"}}),
        );
    }
    if !tail.omit_stop {
        frames.push(json!({"type":"message_stop"}));
    }
    frames
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect::<String>()
}

fn response_from_stream(mut wire: Vec<u8>) -> Value {
    let events = drain_events(&mut wire)
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.data).unwrap())
        .collect::<Vec<_>>();
    let terminal = events
        .iter()
        .filter(|event| {
            matches!(
                event["type"].as_str(),
                Some("response.completed" | "response.incomplete" | "response.failed")
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(terminal.len(), 1, "{events:?}");
    assert_eq!(events.last(), terminal.first().copied());
    let response = terminal[0]["response"].clone();
    for item in response["output"].as_array().unwrap() {
        if item["type"] != "message" {
            continue;
        }
        let id = &item["id"];
        let deltas = events
            .iter()
            .filter(|event| {
                event["type"] == "response.output_text.delta" && &event["item_id"] == id
            })
            .map(|event| event["delta"].as_str().unwrap())
            .collect::<String>();
        assert_eq!(deltas, item["content"][0]["text"].as_str().unwrap());
        let done = events
            .iter()
            .filter(|event| {
                event["type"] == "response.output_item.done" && &event["item"]["id"] == id
            })
            .collect::<Vec<_>>();
        assert_eq!(done.len(), 1);
        assert_eq!(&done[0]["item"], item);
    }
    response
}

fn messages(response: &Value) -> Vec<(&str, &str)> {
    response["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "message")
        .map(|item| {
            (
                item["phase"].as_str().unwrap(),
                item["content"][0]["text"].as_str().unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn browser_completion_splits_reserved_prefix_and_reports_missing_answer() {
    for stream in [true, false] {
        let mut request = browser_request();
        request["stream"] = json!(stream);
        let response = browser_fixture(request.clone(), &[&[MARKER]], "end_turn", false).await;
        assert_eq!(response["status"], "incomplete");
        assert_eq!(response["incomplete_details"], json!({}));
        assert_eq!(messages(&response), [("commentary", MARKER)]);
        let split = browser_fixture(
            request.clone(),
            &[&[&MARKER[..9]], &[&MARKER[9..]]],
            "end_turn",
            false,
        )
        .await;
        assert_eq!(split["status"], "incomplete");
        assert_eq!(split["incomplete_details"], json!({}));
        assert_eq!(messages(&split), [("commentary", MARKER)]);
        // Mixed in one block, fragmented marker, and a new upstream text block.
        for blocks in [
            vec![vec![MARKER, ANSWER]],
            vec![vec![
                &MARKER[..9],
                &MARKER[9..MARKER.len() - 1],
                &MARKER[MARKER.len() - 1..],
                ANSWER,
            ]],
            vec![vec![MARKER], vec![ANSWER]],
            vec![vec![&MARKER[..9]], vec![&MARKER[9..], ANSWER]],
            vec![vec![&MARKER[..9]], vec![&MARKER[9..]], vec![ANSWER]],
        ] {
            let blocks = blocks.iter().map(Vec::as_slice).collect::<Vec<_>>();
            let response = browser_fixture(request.clone(), &blocks, "end_turn", false).await;
            assert_eq!(response["status"], "completed");
            assert_eq!(
                messages(&response),
                [("commentary", MARKER), ("final_answer", ANSWER)]
            );
        }
        let long_answer = format!("\n{}", "\u{4e2d}".repeat(600));
        let joined = format!("{MARKER}{long_answer}");
        let response = browser_fixture(request.clone(), &[&[&joined]], "end_turn", false).await;
        assert_eq!(
            messages(&response),
            [
                ("commentary", MARKER),
                ("final_answer", long_answer.as_str())
            ]
        );
        let normal =
            browser_fixture(request.clone(), &[&["The sample is 7."]], "end_turn", false).await;
        assert_eq!(messages(&normal), [("final_answer", "The sample is 7.")]);
    }
}

#[tokio::test]
async fn browser_completion_preserves_ordinary_text_and_invalid_or_historical_tools() {
    let request = browser_request();
    for text in [
        format!("Example: {MARKER}"),
        format!("`{MARKER}`"),
        format!("{MARKER}suffix"),
        "::browser-complete{title=\"\"}".to_owned(),
        "::browser-complete{title=\"unfinished".to_owned(),
        format!("::browser-complete{{title=\"{}\"}}", "a".repeat(1500)),
    ] {
        let response = browser_fixture(request.clone(), &[&[&text]], "end_turn", false).await;
        assert_eq!(response["status"], "completed");
        assert_eq!(messages(&response), [("final_answer", text.as_str())]);
    }
    let mut cases = Vec::new();
    let mut undeclared = request.clone();
    undeclared["tools"][0]["tools"][0]["description"] = json!("Local fixture.");
    cases.push(undeclared);
    for description in [
        format!("Example only: {MARKER}"),
        format!("Do not emit {MARKER}"),
        format!("{COMPLETION_RULE}bogus\n\n{CONTINUE_ROW}"),
        format!("{COMPLETION_RULE} Do not follow the preceding example.\n\n{CONTINUE_ROW}"),
        format!("Do not use this declaration:\n{COMPLETION_RULE}\n\n{CONTINUE_ROW}"),
        COMPLETION_RULE.to_owned(),
        CONTINUE_ROW.to_owned(),
        format!("> {COMPLETION_RULE}\n\n{CONTINUE_ROW}"),
        format!("{COMPLETION_RULE}\n\n> {CONTINUE_ROW}"),
        format!("```text\n{COMPLETION_RULE}\n{CONTINUE_ROW}\n```"),
        format!("~~~text\n{COMPLETION_RULE}\n{CONTINUE_ROW}\n~~~"),
        format!("````markdown\n```\n{COMPLETION_RULE}\n\n{CONTINUE_ROW}\n```\n````"),
        format!("```markdown\n```text\n{COMPLETION_RULE}\n\n{CONTINUE_ROW}\n```"),
        format!("~~~markdown\n~~~text\n{COMPLETION_RULE}\n\n{CONTINUE_ROW}\n~~~"),
        format!("~~~~markdown\n~~~\n{COMPLETION_RULE}\n\n{CONTINUE_ROW}\n~~~\n~~~~"),
        format!("   ````markdown\n   ```\n{COMPLETION_RULE}\n\n{CONTINUE_ROW}\n   ```\n   ````"),
        format!("> Example:\n{COMPLETION_RULE}\n{CONTINUE_ROW}"),
        format!("<pre>\n\n{COMPLETION_RULE}\n\n{CONTINUE_ROW}\n\n</pre>"),
        format!("<CoDe class=sample>\n\n{COMPLETION_RULE}\n\n{CONTINUE_ROW}\n\n</CoDe>"),
        format!("<!--\n\n{COMPLETION_RULE}\n\n{CONTINUE_ROW}\n\n-->"),
        format!("<script>\n\n{COMPLETION_RULE}\n\n{CONTINUE_ROW}\n\n</script>"),
        format!("- Example:\n\n  {COMPLETION_RULE}\n\n  {CONTINUE_ROW}"),
        format!("    {COMPLETION_RULE}\n    {CONTINUE_ROW}"),
        format!(
            "{}\n\n{CONTINUE_ROW}",
            COMPLETION_RULE.split('.').next().unwrap()
        ),
        format!("{COMPLETION_RULE}\n\n{CONTINUE_ROW}bogus"),
        "Mixin CUA commentary protocol v1: ::browser-complete{title=\"<title>\"}".to_owned(),
    ] {
        let mut request = request.clone();
        request["tools"][0]["tools"][0]["description"] = json!(description);
        cases.push(request);
    }
    let mut prior = request.clone();
    prior["input"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"message","role":"user","content":"Quote the marker."}));
    cases.push(prior);
    let mut mismatched = request.clone();
    mismatched["input"][2]["call_id"] = json!("call_other");
    cases.push(mismatched);
    let mut unrelated = request.clone();
    unrelated["input"][1]["namespace"] = json!("mcp__example");
    cases.push(unrelated);
    let mut invalid = request.clone();
    invalid["input"][1]["arguments"] = json!("{}");
    cases.push(invalid);
    let mut invalid_output = request.clone();
    invalid_output["input"][2]["output"] = json!([]);
    cases.push(invalid_output);
    let mut blank_output = request.clone();
    blank_output["input"][2]["output"] = json!([{"type":"input_text","text":"  \n"}]);
    cases.push(blank_output);
    let mut closed_turn = request.clone();
    closed_turn["input"].as_array_mut().unwrap().push(json!({"role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Finished."}]}));
    cases.push(closed_turn);
    for (index, case) in cases.into_iter().enumerate() {
        let description = case["tools"][0]["tools"][0]["description"].clone();
        let response = browser_fixture(case, &[&[MARKER]], "end_turn", false).await;
        assert_eq!(
            response["status"], "completed",
            "case {index}: {description}"
        );
        assert_eq!(messages(&response), [("final_answer", MARKER)]);
    }
}

#[tokio::test]
async fn browser_completion_matches_only_both_existing_direct_tool_rules() {
    let mut request = browser_request();
    let rule = COMPLETION_RULE
        .replace("standalone assistant", "standalone   assistant")
        .replace("containing only", "containing\r\nonly");
    let row = CONTINUE_ROW
        .replace("final reply", "final  reply")
        .replace("same response", "same   response");
    request["tools"][0]["tools"][0]["description"] = json!(format!(
        "Local fixture.\r\n\r\n   ````text\r\n   ```\r\nExample only.\r\n   ````   \r\n\r\n> Unrelated example\r\nstill quoted.\r\n\r\n<pre>\r\nLocal example\r\n</pre>\r\n\r\n<!-- ignored comment -->\r\n\r\n{rule} Use 3\u{2013}6 words starting with a past-tense verb to describe the observed outcome. Omit identifiers.\r\n\r\n{row}"
    ));
    let response = browser_fixture(request.clone(), &[&[MARKER]], "end_turn", false).await;
    assert_eq!(response["status"], "incomplete");
    assert_eq!(response["incomplete_details"], json!({}));
    for (namespace, name) in [("mcp__cua_repl_other", "js"), ("mcp__cua_repl", "js_reset")] {
        let mut unrelated = request.clone();
        unrelated["tools"][0]["name"] = json!(namespace);
        unrelated["tools"][0]["tools"][0]["name"] = json!(name);
        unrelated["input"][1]["namespace"] = json!(namespace);
        unrelated["input"][1]["name"] = json!(name);
        let response = browser_fixture(unrelated, &[&[MARKER]], "end_turn", false).await;
        assert_eq!(response["status"], "completed");
        assert_eq!(messages(&response), [("final_answer", MARKER)]);
    }
}

#[tokio::test]
async fn browser_completion_preserves_existing_tool_and_truncation_terminal_semantics() {
    for lite in [false, true] {
        let request = if lite {
            lite_browser_request(browser_request())
        } else {
            browser_request()
        };
        let response = browser_fixture(request.clone(), &[&[MARKER]], "max_tokens", false).await;
        assert_eq!(response["status"], "incomplete");
        assert_eq!(
            response["incomplete_details"]["reason"],
            "max_output_tokens"
        );
        assert_eq!(messages(&response), [("commentary", MARKER)]);
        let response = browser_fixture(request.clone(), &[&[MARKER]], "tool_use", true).await;
        assert_eq!(response["status"], "completed");
        assert_eq!(messages(&response), [("commentary", MARKER)]);
        assert!(
            response["output"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["type"] == "function_call" && item["call_id"] == "call_next")
        );
        let response = browser_fixture(request, &[&[MARKER]], "stop_sequence", false).await;
        assert_eq!(response["status"], "incomplete");
        assert_eq!(response["incomplete_details"], json!({}));
    }
}

#[tokio::test]
async fn browser_completion_waits_for_usage_and_authoritative_terminal() {
    for stream in [true, false] {
        let mut request = browser_request();
        request["stream"] = json!(stream);
        for omit_stop in [false, true] {
            let response = browser_fixture_with_tail(
                request.clone(),
                &[&[MARKER]],
                "end_turn",
                false,
                FixtureTail {
                    extra_usage: Some(17),
                    omit_stop,
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(response["status"], "incomplete");
            assert_eq!(response["incomplete_details"], json!({}));
            assert_eq!(response["usage"]["output_tokens"], 17);
            assert_eq!(messages(&response), [("commentary", MARKER)]);
        }
        let response = browser_fixture_with_tail(
            request.clone(),
            &[&[MARKER]],
            "end_turn",
            false,
            FixtureTail {
                late_error: true,
                ..Default::default()
            },
        )
        .await;
        if stream {
            assert_eq!(response["status"], "failed");
        }
    }
}

async fn run_marker_caption_search_request(request: Value, text_chunks: &[&str]) -> Value {
    let stream = request["stream"] == true;
    let mut frames = vec![
        json!({"type":"message_start","message":{"id":"fixture","model":"DeepSeek-V4-Flash","role":"assistant","content":[],"usage":{"input_tokens":8,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":MARKER}}),
        json!({"type":"content_block_stop","index":0}),
    ];
    if !text_chunks.is_empty() {
        frames.push(json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}));
        for chunk in text_chunks {
            frames.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":chunk}}));
        }
        frames.push(json!({"type":"content_block_stop","index":1}));
    }
    frames.extend([
        json!({"type":"content_block_start","index":2,"content_block":{"type":"server_tool_use","name":"web_search"}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":""}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"content_block_start","index":3,"content_block":{"type":"web_search_tool_result","content":[]}}),
        json!({"type":"content_block_stop","index":3}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}),
        json!({"type":"message_stop"}),
    ]);
    let sse = frames
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect::<String>();
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post(move || {
            let sse = sse.clone();
            async move { ([(header::CONTENT_TYPE, "text/event-stream")], sse) }
        }),
    ))
    .await;
    let gateway = spawn_gateway(upstream).await;
    let reply = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    if stream {
        response_from_stream(reply.bytes().await.unwrap().to_vec())
    } else {
        reply.json::<Value>().await.unwrap()
    }
}

#[tokio::test]
async fn marker_followed_by_skipped_empty_web_search_still_needs_answer() {
    for stream in [true, false] {
        let mut request = browser_request();
        request["stream"] = json!(stream);
        let result =
            run_marker_caption_search_request(request, &["Search results for query: "]).await;
        assert_eq!(result["status"], "incomplete", "{result}");
        assert_eq!(messages(&result), [("commentary", MARKER)], "{result}");
    }
}

#[tokio::test]
async fn marker_followed_by_partial_caption_word_and_skipped_search_completes() {
    for stream in [true, false] {
        for chunks in [vec!["Search"], vec!["Sea", "rch"]] {
            let mut request = browser_request();
            request["stream"] = json!(stream);
            let result = run_marker_caption_search_request(request, &chunks).await;
            assert_eq!(result["status"], "completed", "chunks={chunks:?}: {result}");
            let texts: Vec<&str> = result["output"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "message")
                .map(|item| item["content"][0]["text"].as_str().unwrap())
                .collect();
            assert_eq!(texts, vec![MARKER, "Search"], "chunks={chunks:?}: {result}");
        }
    }
}

// Codex 0.180.0-alpha.5.1 sends its current direct tool catalog as one
// developer additional_tools item when Responses Lite is active, rather
// than as top-level tools. Use the real Baidu Messages path for both forms.
fn lite_browser_request(mut request: Value) -> Value {
    let tools = request.as_object_mut().unwrap().remove("tools").unwrap();
    request["input"].as_array_mut().unwrap().insert(
        0,
        json!({"type":"additional_tools","role":"developer","tools":tools}),
    );
    request
}

fn baidu_browser_config(upstream: String, context: bool) -> GatewayConfig {
    let mut config = test_config(upstream.clone());
    let mut provider = ProviderPreset::BaiduOneApi.create("baidu-oneapi", "fixture-key");
    provider.base_url = upstream;
    provider.request_policy.baidu_auth_bridge = None;
    provider.request_policy.baidu_code_report = false;
    provider.quota_url = None;
    provider.protocol = ProviderProtocol::AnthropicMessages;
    provider.api_path = "/v1/messages".to_owned();
    provider.anthropic_version = Some("2023-06-01".to_owned());
    provider.cached_models = vec![ProviderModel {
        id: "DeepSeek-V4.1-Flash-1214".to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec!["DeepSeek-V4.1-Flash-1214".to_owned()];
    config.providers = vec![provider];
    config.context.enabled = context;
    config
}

fn baidu_browser_request(lite: bool) -> Value {
    let mut request = browser_request();
    request["model"] = json!("DeepSeek-V4.1-Flash-1214-baidu-oneapi");
    if lite {
        lite_browser_request(request)
    } else {
        request
    }
}

async fn browser_upstream(text: &str, call_first: bool) -> (String, Arc<Mutex<Vec<Value>>>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let requests = captured.clone();
    let sse = browser_sse(&[&[text]], "end_turn", false, &FixtureTail::default());
    let upstream = spawn_router(Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            let sse = sse.clone();
            async move {
                let mut recorded = captured.lock().unwrap();
                let response = if call_first && recorded.is_empty() {
                    let tool = body["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|tool| {
                            tool["name"].as_str().is_some_and(|name| {
                                name.contains("cua_repl") && name.ends_with("js")
                            })
                        })
                        .unwrap();
                    tool_sse_with_id(
                        "call_fixture",
                        tool["name"].as_str().unwrap(),
                        json!({"code":"fixture-only"}),
                    )
                } else {
                    sse
                };
                recorded.push(body);
                ([(header::CONTENT_TYPE, "text/event-stream")], response)
            }
        }),
    ))
    .await;
    (upstream, requests)
}

async fn browser_client_request(
    gateway: &str,
    session: &str,
    mut body: Value,
    lite: bool,
    websocket: bool,
) -> Value {
    if websocket {
        let mut handshake = format!("{}/v1/responses", gateway.replacen("http://", "ws://", 1))
            .into_client_request()
            .unwrap();
        handshake
            .headers_mut()
            .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
        handshake
            .headers_mut()
            .insert("x-session-id", session.parse().unwrap());
        if lite {
            body["client_metadata"] =
                json!({"ws_request_header_x_openai_internal_codex_responses_lite":"true"});
        }
        body["type"] = json!("response.create");
        let (mut socket, _) = connect_async(handshake).await.unwrap();
        socket
            .send(WsMessage::Text(body.to_string().into()))
            .await
            .unwrap();
        return browser_ws_response(&mut socket).await;
    }
    let mut request = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", session);
    if lite {
        request = request.header("x-openai-internal-codex-responses-lite", "true");
    }
    let reply = request.json(&body).send().await.unwrap();
    let status = reply.status();
    let wire = reply.bytes().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&wire));
    response_from_stream(wire.to_vec())
}

async fn browser_ws_response<S>(socket: &mut S) -> Value
where
    S: futures_util::Stream<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let frames = websocket_response_frames(socket).await;
    let wire = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect::<String>();
    response_from_stream(wire.into_bytes())
}

fn assert_browser_result(result: &Value, mixed: bool, enabled: bool) {
    let text = format!("{MARKER}{}", if mixed { ANSWER } else { "" });
    if !enabled {
        assert_eq!(result["status"], "completed", "{result}");
        assert_eq!(messages(result), [("final_answer", text.as_str())]);
    } else if mixed {
        assert_eq!(result["status"], "completed", "{result}");
        assert_eq!(
            messages(result),
            [("commentary", MARKER), ("final_answer", ANSWER)]
        );
    } else {
        assert_eq!(result["status"], "incomplete", "{result}");
        assert_eq!(result["incomplete_details"], json!({}));
        assert_eq!(messages(result), [("commentary", MARKER)]);
    }
}

fn upstream_has_browser_tool(body: &Value) -> bool {
    body["tools"].as_array().is_some_and(|tools| {
        tools.iter().any(|t| {
            t["name"]
                .as_str()
                .is_some_and(|n| n.contains("cua_repl") && n.ends_with("js"))
        })
    })
}

#[tokio::test]
async fn browser_completion_uses_current_lite_catalog_on_baidu_messages() {
    for mixed in [false, true] {
        let text = format!("{MARKER}{}", if mixed { ANSWER } else { "" });
        let (upstream, requests) = browser_upstream(&text, false).await;
        for context in [false, true] {
            let gateway =
                spawn_gateway_with_config(baidu_browser_config(upstream.clone(), context)).await;
            for lite in [false, true] {
                for websocket in [false, true] {
                    let session = format!("browser-{mixed}-{context}-{lite}-{websocket}");
                    let result = browser_client_request(
                        &gateway,
                        &session,
                        baidu_browser_request(lite),
                        lite,
                        websocket,
                    )
                    .await;
                    assert_browser_result(&result, mixed, true);
                    let recorded = requests.lock().unwrap();
                    let body = recorded.last().unwrap();
                    assert!(upstream_has_browser_tool(body), "{body}");
                    assert!(
                        body["messages"].to_string().contains("fixture-ok"),
                        "{body}"
                    );
                }
            }
        }
        assert_eq!(requests.lock().unwrap().len(), 8);
    }
}

#[tokio::test]
async fn browser_completion_lite_websocket_delta_uses_reconstructed_current_pair() {
    for (context, mixed) in [(false, false), (false, true), (true, false), (true, true)] {
        let text = format!("{MARKER}{}", if mixed { ANSWER } else { "" });
        let (upstream, requests) = browser_upstream(&text, true).await;
        let gateway = spawn_gateway_with_config(baidu_browser_config(upstream, context)).await;
        let mut handshake = format!("{}/v1/responses", gateway.replacen("http://", "ws://", 1))
            .into_client_request()
            .unwrap();
        handshake
            .headers_mut()
            .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
        handshake
            .headers_mut()
            .insert("x-session-id", "browser-delta".parse().unwrap());
        let (mut socket, _) = connect_async(handshake).await.unwrap();
        let mut body = baidu_browser_request(true);
        let items = body["input"].as_array_mut().unwrap();
        let output = items.pop().unwrap();
        items.pop();
        body["type"] = json!("response.create");
        body["client_metadata"] =
            json!({"ws_request_header_x_openai_internal_codex_responses_lite":"true"});
        socket
            .send(WsMessage::Text(body.to_string().into()))
            .await
            .unwrap();
        let first = browser_ws_response(&mut socket).await;
        assert_eq!(first["status"], "completed", "{first}");
        assert!(
            first["output"].as_array().unwrap().iter().any(|item| {
                item["type"] == "function_call"
                    && item["namespace"] == "mcp__cua_repl"
                    && item["name"] == "js"
                    && item["call_id"] == output["call_id"]
            }),
            "{first}"
        );
        // An actual delta: no original inventory, user message, or call.
        let delta = json!({
            "type":"response.create", "model":body["model"],
            "previous_response_id":first["id"], "input":[output],
            "client_metadata":body["client_metadata"]
        });
        socket
            .send(WsMessage::Text(delta.to_string().into()))
            .await
            .unwrap();
        let result = browser_ws_response(&mut socket).await;
        assert_browser_result(&result, mixed, true);
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert!(upstream_has_browser_tool(&recorded[1]));
        assert!(recorded[1]["messages"].to_string().contains("fixture-ok"));
    }
}

#[tokio::test]
async fn browser_completion_lite_ignores_inactive_or_noncanonical_declarations() {
    let (upstream, requests) = browser_upstream(MARKER, false).await;
    let gateway = spawn_gateway_with_config(baidu_browser_config(upstream, false)).await;
    for case in [
        "none",
        "allowed",
        "hidden",
        "quoted",
        "replacement",
        "top_empty",
        "stale",
        "duplicate",
    ] {
        let mut body = baidu_browser_request(true);
        let mut expected_tool = false;
        match case {
            "none" => body["tool_choice"] = json!("none"),
            "allowed" => {
                body["tool_choice"] = json!({"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"next_step"}]})
            }
            "hidden" => body["input"][0]["tools"][0]["tools"][0]["defer_loading"] = json!(true),
            "quoted" => {
                body["input"][0]["tools"][0]["tools"][0]["description"] =
                    json!(format!("> {COMPLETION_RULE}\n\n{CONTINUE_ROW}"));
                expected_tool = true;
            }
            "replacement" => body["input"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type":"additional_tools","role":"developer","tools":[]})),
            "top_empty" => body["tools"] = json!([]),
            "stale" => {
                let mut later = body["input"].as_array().unwrap()[1..].to_vec();
                later[0]["content"] = json!("new user turn");
                later[1]["call_id"] = json!("new_call");
                later[2]["call_id"] = json!("new_call");
                body["input"].as_array_mut().unwrap().extend(later);
            }
            "duplicate" => {
                let output = body["input"][3].clone();
                body["input"].as_array_mut().unwrap().push(output);
                expected_tool = true;
            }
            _ => unreachable!(),
        }
        let result = browser_client_request(&gateway, case, body, true, false).await;
        assert_browser_result(&result, false, false);
        assert_eq!(
            upstream_has_browser_tool(requests.lock().unwrap().last().unwrap()),
            expected_tool,
            "{case}"
        );
    }
    assert_eq!(requests.lock().unwrap().len(), 8);
}

async fn browser_checkpoint(gateway: &str, session: &str) -> Value {
    let mut old = baidu_browser_request(true);
    old.as_object_mut().unwrap().remove("stream");
    old["input"][2]["call_id"] = json!("old_call");
    old["input"][3]["call_id"] = json!("old_call");
    old["input"].as_array_mut().unwrap().push(
        json!({"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Archived answer."}]}),
    );
    let compact = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses/compact"))
        .header("x-openai-internal-codex-responses-lite", "true")
        .header("x-session-id", session)
        .bearer_auth("gateway-key")
        .json(&old)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let checkpoint = compact["output"][0].clone();
    assert!(
        checkpoint["encrypted_content"]
            .as_str()
            .unwrap()
            .starts_with("codex-mixin:context:v2:")
    );
    checkpoint
}

#[tokio::test]
async fn browser_completion_read_only_checkpoint_retains_only_live_tool_scope() {
    for mixed in [false, true] {
        let text = format!("{MARKER}{}", if mixed { ANSWER } else { "" });
        let (upstream, requests) = browser_upstream(&text, false).await;
        let config = baidu_browser_config(upstream, true);
        let database = tempfile::tempdir().unwrap();
        let path = database.path().join("context.db");
        let gateway = spawn_gateway_with_context(config.clone(), &path).await;
        let modes = [
            "current",
            "empty",
            "allowed",
            "allowed_current",
            "replacement",
            "top_empty",
            "omitted",
            "post_update",
            "ambiguous",
        ];
        let mut checkpoints = Vec::new();
        for mode in modes {
            checkpoints.push(browser_checkpoint(&gateway, mode).await);
        }
        assert!(requests.lock().unwrap().is_empty());
        let mut config = config;
        config.context.enabled = false;
        let gateway = spawn_gateway_with_context(config, &path).await;
        for (mode, checkpoint) in modes.into_iter().zip(checkpoints) {
            let mut body = baidu_browser_request(true);
            body["input"].as_array_mut().unwrap().insert(1, checkpoint);
            let expected = matches!(mode, "current" | "post_update" | "allowed_current");
            match mode {
                "empty" => body["input"][0]["tools"] = json!([]),
                "allowed" => {
                    body["tool_choice"] = json!({"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"next_step"}]})
                }
                "allowed_current" => {
                    body["tool_choice"] = json!({"type":"allowed_tools","mode":"auto","tools":[{"type":"function","namespace":"mcp__cua_repl","name":"js"}]})
                }
                "ambiguous" => {
                    let ignored = body["input"][0].clone();
                    body["input"][0]["tools"] = json!([]);
                    body["input"].as_array_mut().unwrap().insert(1, ignored);
                }
                "replacement" => body["input"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"type":"additional_tools","role":"developer","tools":[]})),
                "top_empty" => body["tools"] = json!([]),
                "omitted" => {
                    body["input"].as_array_mut().unwrap().remove(0);
                }
                "post_update" => {
                    let inventory = body["input"].as_array_mut().unwrap().remove(0);
                    body["input"].as_array_mut().unwrap().insert(1, inventory);
                }
                _ => {}
            }
            let result = browser_client_request(&gateway, mode, body.clone(), true, false).await;
            assert_browser_result(&result, mixed, expected);
            assert_eq!(
                upstream_has_browser_tool(requests.lock().unwrap().last().unwrap()),
                expected,
                "{mode}"
            );
            // The identical signed checkpoint is not usable with another owner.
            let before = requests.lock().unwrap().len();
            let reply = reqwest::Client::new()
                .post(format!("{gateway}/v1/responses"))
                .bearer_auth("gateway-key")
                .header("x-session-id", "different-owner")
                .header("x-openai-internal-codex-responses-lite", "true")
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
            assert_eq!(requests.lock().unwrap().len(), before);
            if mode == "current" {
                let checkpoint = &mut body["input"][1]["encrypted_content"];
                *checkpoint = json!(format!("{}invalid", checkpoint.as_str().unwrap()));
                let reply = reqwest::Client::new()
                    .post(format!("{gateway}/v1/responses"))
                    .bearer_auth("gateway-key")
                    .header("x-session-id", mode)
                    .header("x-openai-internal-codex-responses-lite", "true")
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
                assert_eq!(requests.lock().unwrap().len(), before);
            }
        }
        assert_eq!(requests.lock().unwrap().len(), modes.len());
    }
}
