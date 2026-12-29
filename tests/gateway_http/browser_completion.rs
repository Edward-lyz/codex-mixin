use super::*;

const MARKER: &str = "::browser-complete{title=\"Checked sample page\"}";
const ANSWER: &str = "\n\nThe sample value is 7.";
const DECLARATION: &str = "Mixin CUA commentary protocol v1: ::browser-complete{title=\"<title>\"}";

fn browser_request() -> Value {
    let mut request = responses_request();
    request["tools"] = json!([
        {"type":"namespace","name":"mcp__cua_repl","description":"Tools in the mcp__cua_repl namespace.","tools":[
            {"type":"function","name":"js","description":format!("{DECLARATION}\nLocal read-only fixture."),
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
    let sse = frames
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect::<String>();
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
        format!("{DECLARATION}bogus"),
        format!("Do not use this declaration:\n{DECLARATION}"),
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
    for case in cases {
        let response = browser_fixture(case, &[&[MARKER]], "end_turn", false).await;
        assert_eq!(response["status"], "completed");
        assert_eq!(messages(&response), [("final_answer", MARKER)]);
    }
}

#[tokio::test]
async fn browser_completion_preserves_existing_tool_and_truncation_terminal_semantics() {
    let request = browser_request();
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
