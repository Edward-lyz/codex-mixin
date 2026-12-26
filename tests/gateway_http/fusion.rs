use super::*;

fn critique_policy() -> FusionPolicy {
    FusionPolicy {
        version: codex_mixin::config::FUSION_POLICY_VERSION,
        cost_weight_pct: 100,
        cascade_accept_score: 3,
        max_critics: 3,
        sticky_cache_min_tokens: 3_000,
        sticky_switch_margin: 22,
        rules: vec![FusionDecisionRule {
            id: "test.force_critique".to_owned(),
            min_complexity: None,
            max_complexity: None,
            min_verifiability: None,
            max_verifiability: None,
            min_failure_pressure: None,
            require_tools: None,
            min_context_tokens: None,
            pattern: FusionWorkflowPattern::Critique,
            root_role: FusionModelRole::Strong,
            root_effort: None,
            draft_effort: None,
            critic_effort: None,
            judge_effort: None,
        }],
    }
}

fn critique_fusion_profile() -> FusionProfile {
    let mut profile = fusion_profile();
    profile.policy = Some(critique_policy());
    profile
}

fn coding_tools() -> Value {
    json!([{
        "type": "function",
        "name": "exec_command",
        "description": "Run a terminal command",
        "parameters": {
            "type": "object",
            "properties": {"cmd": {"type": "string"}},
            "required": ["cmd"]
        }
    }])
}

fn custom_text_sse(text: &str) -> String {
    let delta = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": text}
    });
    format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"mock\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{{\"input_tokens\":10,\"output_tokens\":0}}}}}}\n\n\
event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
event: content_block_delta\ndata: {delta}\n\n\
event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":12}}}}\n\n\
event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    )
}

async fn spawn_scripted_fusion_upstream(
    responder: impl Fn(&str, &Value, usize) -> (StatusCode, String) + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<Value>>>) {
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let responder = Arc::new(responder);
    let app = Router::new().route(
        "/v1/messages",
        post({
            let requests = Arc::clone(&requests);
            let responder = Arc::clone(&responder);
            move |Json(body): Json<Value>| {
                let requests = Arc::clone(&requests);
                let responder = Arc::clone(&responder);
                async move {
                    let model = body["model"].as_str().unwrap_or_default().to_owned();
                    let index = {
                        let mut guard = requests.lock().unwrap();
                        let count = guard.iter().filter(|r| r["model"] == model).count();
                        guard.push(body.clone());
                        count
                    };
                    let (status, payload) = responder(&model, &body, index);
                    if !status.is_success() {
                        return (status, payload).into_response();
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(payload))
                        .unwrap()
                }
            }
        }),
    );
    let url = spawn_router(app).await;
    (url, requests)
}

#[tokio::test]
async fn fusion_adaptive_single_cascade_accept_and_repair() {
    let (upstream_url, requests) = spawn_scripted_fusion_upstream(|model, body, _idx| {
        let prompt = body.to_string();
        match model {
            "panel-a" => (StatusCode::OK, custom_text_sse("fast draft answer")),
            "judge" if prompt.contains("REJECT_ME") => (
                StatusCode::OK,
                custom_text_sse(
                    r#"{"score":2,"verdict":"repair","issues":["missed boundary check"],"repair_guidance":"add explicit empty check"}"#,
                ),
            ),
            "judge" => (
                StatusCode::OK,
                custom_text_sse(
                    r#"{"score":4,"verdict":"accept","issues":[],"repair_guidance":""}"#,
                ),
            ),
            "final" => (StatusCode::OK, custom_text_sse("repaired final answer")),
            _ => (StatusCode::OK, custom_text_sse("other")),
        }
    })
    .await;

    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![fusion_profile()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    // 1. Routine turn -> Single on fast_model (only 1 upstream call).
    let mut routine = responses_request();
    routine["model"] = json!("auto/default");
    routine["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"explain what a mutex is"}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-routine")
        .json(&routine)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(body.contains("fast draft answer"), "{body}");
    assert!(body.contains("Single -> panel-a-custom"), "{body}");
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(requests.lock().unwrap()[0]["model"], "panel-a");

    // 2. Medium verifiable coding turn -> Cascade accept (score 4 >= 3: 2 calls, no final call).
    let mut cascade_ok = responses_request();
    cascade_ok["model"] = json!("auto/default");
    cascade_ok["tools"] = coding_tools();
    cascade_ok["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"fix the bug in src/parser.rs and run cargo test"}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-cascade-accept")
        .json(&cascade_ok)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(body.contains("fast draft answer"), "{body}");
    assert!(body.contains("Fusion · Cascade Review"), "{body}");
    assert!(body.contains("Accepted draft"), "{body}");
    {
        let captured = requests.lock().unwrap();
        let models: Vec<&str> = captured[1..]
            .iter()
            .map(|r| r["model"].as_str().unwrap())
            .collect();
        assert_eq!(models, ["panel-a", "judge"]);
    }

    // 3. Verifiable coding turn with low judge score (2 < 3) -> Cascade repair on final_model.
    let mut cascade_repair = cascade_ok;
    cascade_repair["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"fix the bug in src/parser.rs and run cargo test REJECT_ME"}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-cascade-repair")
        .json(&cascade_repair)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(body.contains("repaired final answer"), "{body}");
    assert!(body.contains("Escalated to"), "{body}");
    {
        let captured = requests.lock().unwrap();
        let repair_turn = &captured[3..];
        let models: Vec<&str> = repair_turn
            .iter()
            .map(|r| r["model"].as_str().unwrap())
            .collect();
        assert_eq!(models, ["panel-a", "judge", "final"]);
        let final_req = repair_turn.last().unwrap();
        assert!(
            !final_req["system"].to_string().contains("CASCADE_REVIEW"),
            "repair context must stay out of system prompt"
        );
        assert!(
            final_req["messages"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()
                .to_string()
                .contains("missed boundary check")
        );
    }
}

#[tokio::test]
async fn fusion_cascade_shares_the_draft_timeout_across_tool_steps() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let upstream = Router::new().route(
        "/v1/messages",
        post({
            let calls = calls.clone();
            move |Json(body): Json<Value>| {
                let calls = calls.clone();
                async move {
                    let model = body["model"].as_str().unwrap();
                    calls.lock().unwrap().push(model.to_owned());
                    let payload = match model {
                        "panel-a" => {
                            // Both requests individually fit the 1.5 s budget, but
                            // together they must yield to the strong model.
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            custom_tool_call_sse(
                                "next-check",
                                "exec_command",
                                &json!({"cmd":"make test"}),
                            )
                        }
                        "final" if body["messages"].to_string().contains("checks complete") => {
                            custom_text_sse("completed by primary")
                        }
                        _ => custom_text_sse("unexpected call"),
                    };
                    ([(header::CONTENT_TYPE, "text/event-stream")], payload)
                }
            }
        }),
    );
    let mut config = test_config(spawn_router(upstream).await);
    let mut profile = fusion_profile();
    profile.timeout_ms = 1_500;
    config.fusion_profiles = vec![profile];
    let base = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let send = |body: &Value| {
        client
            .post(format!("{base}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("thread-id", "bounded-cascade")
            .json(body)
            .send()
    };
    let mut request = responses_request();
    request["model"] = json!("auto/default");
    request["tools"] = coding_tools();
    request["input"] = json!([{"type":"message","role":"user","content":"Fix the bug in src/lib.rs and run cargo test"}]);
    let first = send(&request).await.unwrap().text().await.unwrap();
    assert!(first.contains("next-check"), "{first}");
    request["input"].as_array_mut().unwrap().extend([
        json!({"type":"function_call","name":"exec_command","call_id":"next-check","arguments":"{\"cmd\":\"make test\"}"}),
        json!({"type":"function_call_output","call_id":"next-check","output":"checks complete"}),
    ]);
    let second = send(&request).await.unwrap().text().await.unwrap();
    assert!(second.contains("completed by primary"), "{second}");
    assert_eq!(*calls.lock().unwrap(), ["panel-a", "panel-a", "final"]);
}

#[tokio::test]
async fn fusion_reloads_recover_review_from_a_replayed_turn_but_not_an_unknown_delta() {
    use codex_mixin::server::{ServeExit, serve_with_reloads};
    use tokio::sync::oneshot;

    let (upstream, calls) = spawn_scripted_fusion_upstream(|model, body, idx| {
        let result = if model != "final" {
            custom_text_sse(r#"{"verdict":"approve","summary":"reviewed after reload"}"#)
        } else if idx == 0 {
            custom_tool_call_sse("check-edit", "exec_command", &json!({"cmd":"make test"}))
        } else if body["messages"].to_string().contains("CRITIQUE_FEEDBACK") {
            custom_text_sse("checked answer")
        } else {
            custom_text_sse("draft after tool")
        };
        (StatusCode::OK, result)
    })
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = test_config(upstream);
    config.bind = listener.local_addr().unwrap();
    config.fusion_profiles = vec![critique_fusion_profile()];
    let url = format!("http://{}/v1/responses", config.bind);
    let (reload, changed) = oneshot::channel();
    let (publish, ready) = oneshot::channel();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve_with_reloads(
        config.clone(),
        listener,
        async move |live| {
            live.apply(changed.await.unwrap()).await.unwrap();
            publish.send(()).unwrap();
            stopped.await.unwrap();
            ServeExit::Shutdown
        },
    ));
    let client = reqwest::Client::new();
    let send = |request: &Value, session: &str| {
        client
            .post(&url)
            .bearer_auth("gateway-key")
            .header("thread-id", session)
            .json(request)
            .send()
    };
    let mut request = fusion_request();
    request["tools"] = coding_tools();
    request["input"] = json!([{"role":"user","content":"Fix the editor and run make test"}]);
    let first = send(&request, "reload")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(first.contains("check-edit"), "{first}");

    // A catalogue refresh invalidates cached ownership. Do not carry a previous
    // account's model, workspace or prompt into the replacement runtime.
    config.providers[0].cached_models.push(ProviderModel {
        id: "new-discovery".to_owned(),
        ..Default::default()
    });
    reload.send(config).unwrap();
    ready.await.unwrap();
    let mut delta = request.clone();
    delta["input"] = json!([{"type":"function_call_output","call_id":"other","output":"ok"}]);
    let plain = send(&delta, "other").await.unwrap().text().await.unwrap();
    assert!(
        plain.contains("draft after tool") && !plain.contains("Critique Review"),
        "{plain}"
    );
    request["input"].as_array_mut().unwrap().extend([
        json!({"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"make test\"}","call_id":"check-edit"}),
        json!({"type":"function_call_output","call_id":"check-edit","output":"verification passed"}),
    ]);
    let other = send(&request, "other").await.unwrap().text().await.unwrap();
    assert!(
        other.contains("draft after tool") && !other.contains("Critique Review"),
        "{other}"
    );
    // Same session, unrelated tool result: must not consume the pending review.
    let mut unrelated = request.clone();
    unrelated["input"][0]["content"] = json!("Another task with a reused call ID");
    let foreign = send(&unrelated, "reload")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        foreign.contains("draft after tool") && !foreign.contains("Critique Review"),
        "{foreign}"
    );
    unrelated["input"][0] = request["input"][0].clone();
    unrelated["input"][1]["call_id"] = json!("unrelated");
    unrelated["input"][2]["call_id"] = json!("unrelated");
    let plain = send(&unrelated, "reload")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        plain.contains("draft after tool") && !plain.contains("Critique Review"),
        "{plain}"
    );
    let answer = send(&request, "reload")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
    // The recovered review approves without findings, so the panel short-circuits
    // and the root draft is returned directly instead of a fresh final call.
    assert!(
        answer.contains("draft after tool")
            && answer.contains("Critique Review")
            && answer.contains("Panel approved"),
        "{answer}"
    );
    let captured = calls.lock().unwrap();
    let critics = captured
        .iter()
        .filter(|call| call["model"] != "final")
        .collect::<Vec<_>>();
    assert_eq!(critics.len(), 2);
    assert!(
        critics
            .iter()
            .all(|call| call["messages"].to_string().contains("verification passed"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fusion_repair_survives_unrelated_discovery_but_not_key_rotation() {
    use codex_mixin::server::{ServeExit, serve_with_reloads};
    use tokio::sync::{Notify, oneshot};

    for (during_request, rotate_key) in [(false, false), (true, false), (true, true)] {
        let started = Arc::new(Notify::new());
        let published = Arc::new(Notify::new());
        let arrival = Arc::clone(&started);
        let resume = Arc::clone(&published);
        // Bound both rendezvous by the fixture's own upstream timeout.
        let mut config = test_config(String::new());
        let timeout = config.request_timeout;
        let (upstream, calls) = spawn_scripted_fusion_upstream(move |model, body, idx| {
            let messages = body["messages"].to_string();
            let response = if model != "final" {
                custom_text_sse(r#"{"verdict":"revise","issues":["check both totals"]}"#)
            } else if idx == 0 {
                custom_text_sse("original draft")
            } else if !messages.contains("check both totals") {
                custom_text_sse("no prior review")
            } else if messages.contains("verified both paths") {
                custom_text_sse("finished with review")
            } else {
                // Hold the response across the reload without timing sleeps.
                if during_request {
                    arrival.notify_one();
                    tokio::task::block_in_place(|| {
                        tokio::runtime::Handle::current()
                            .block_on(tokio::time::timeout(timeout, resume.notified()))
                            .unwrap();
                    });
                }
                custom_tool_call_sse("verify", "exec_command", &json!({"cmd":"make test"}))
            };
            (StatusCode::OK, response)
        })
        .await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        config.providers[0].base_url = upstream;
        config.bind = listener.local_addr().unwrap();
        config.fusion_profiles = vec![critique_fusion_profile()];
        let url = format!("http://{}/v1/responses", config.bind);
        let (reload, changed) = oneshot::channel();
        let (publish, ready) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(serve_with_reloads(
            config.clone(),
            listener,
            async move |live| {
                live.apply(changed.await.unwrap()).await.unwrap();
                publish.send(()).unwrap();
                stopped.await.unwrap();
                ServeExit::Shutdown
            },
        ));
        let client = reqwest::Client::new();
        let send = |request: &Value| {
            client
                .post(&url)
                .bearer_auth("gateway-key")
                .header("thread-id", "reload-repair")
                .json(request)
                .send()
        };
        let mut request = fusion_request();
        request["tools"] = coding_tools();
        request["input"] = json!([{"role":"user","content":"Fix the totals and verify"}]);
        // Only an unrelated directory entry was discovered. Changing an
        // actual credential in the same update must still forget the review.
        config.providers[0].cached_models.push(ProviderModel {
            id: "new-discovery".to_owned(),
            ..Default::default()
        });
        if rotate_key {
            config.providers[0].auth.api_key = "rotated-fixture-key".to_owned();
        }
        let first = async {
            let answer = send(&request).await.unwrap().text().await.unwrap();
            if !during_request {
                started.notify_one();
            }
            answer
        };
        let refresh = async {
            tokio::time::timeout(timeout, started.notified())
                .await
                .unwrap();
            reload.send(config).unwrap();
            ready.await.unwrap();
            published.notify_one();
        };
        let (first, ()) = tokio::join!(first, refresh);
        assert!(first.contains("verify"), "{first}");
        request["input"].as_array_mut().unwrap().extend([
            json!({"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"make test\"}","call_id":"verify"}),
            json!({"type":"function_call_output","call_id":"verify","output":"verified both paths"}),
        ]);
        let answer = send(&request).await.unwrap().text().await.unwrap();
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
        let expected = if rotate_key {
            "no prior review"
        } else {
            "finished with review"
        };
        assert!(answer.contains(expected), "{expected}: {answer}");
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call["model"] != "final")
                .count(),
            2
        );
    }
}

#[tokio::test]
async fn fusion_builtin_effort_selects_single_or_accepts_a_passing_cascade() {
    let (upstream_url, requests) = spawn_scripted_fusion_upstream(|model, _, _| {
        let result = match model {
            // A stale, contradictory legacy verdict must not turn a passing
            // built-in score into a second paid solve.
            "judge" => r#"{"score":3,"verdict":"repair"}"#,
            "panel-a" => "fast candidate",
            _ => "strong answer",
        };
        (StatusCode::OK, custom_text_sse(result))
    })
    .await;
    let mut config = test_config(upstream_url);
    let mut standard = fusion_profile();
    standard.effort = FusionEffort::Standard;
    let mut max = fusion_profile();
    max.id = "max".to_owned();
    max.effort = FusionEffort::Max;
    let mut custom = max.clone();
    custom.id = "custom".to_owned();
    custom.policy = Some(max.effective_policy());
    config.fusion_profiles = vec![standard, max, custom];
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    for (route, task, expected) in [
        (
            "default",
            "Refactor the distributed scheduler to fix a concurrent deadlock in src/work.rs and run cargo test",
            vec!["final"],
        ),
        (
            "max",
            "Fix the bug in src/lib.rs and run cargo test",
            vec!["panel-a", "judge"],
        ),
        (
            "custom",
            "Fix the bug in src/lib.rs and run cargo test",
            vec!["panel-a", "judge", "final"],
        ),
    ] {
        let mut request = responses_request();
        request["model"] = json!(format!("auto/{route}"));
        request["tools"] = coding_tools();
        request["input"] = json!([{"role":"user","content":task}]);
        let events = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("x-session-id", route)
            .json(&request)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(events.contains("response.completed"), "{events}");
        let calls = std::mem::take(&mut *requests.lock().unwrap());
        assert_eq!(
            calls
                .iter()
                .map(|v| v["model"].as_str().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[tokio::test]
async fn fusion_preserves_located_findings_and_checks_their_source_before_repair() {
    let (upstream, calls) = spawn_scripted_fusion_upstream(|model, body, idx| {
        let reply = match (model, idx) {
            ("final", 0) => custom_text_sse("Updated the retry path."),
            ("final", _) => custom_text_sse("Checked both paths."),
            ("panel-a", 0) => {
                custom_tool_call_sse("source", "read_file", &json!({"path":"store.rs"}))
            }
            ("panel-a", _) => {
                assert!(body["messages"].to_string().contains("publish(item);"));
                custom_text_sse(
                    r#"{"verdict":"approve","findings":[{
                    "path":"./store.rs","symbol":"commit","quote":"publish(item);",
                    "trigger":"retry on stale data","expected":"no writes",
                    "actual":"publishes before checking","fix":"validate before publish"
                }]}"#,
                )
            }
            ("panel-b", 0) => custom_tool_call_sse(
                "changes",
                "git_inspect",
                &json!({"subcommand":"diff","args":["--","store.rs"]}),
            ),
            _ => custom_text_sse(
                r#"{"verdict":"revise","findings":[{
                "path":"ghost.rs","symbol":"clear","quote":"clear_all();",
                "trigger":"restart","expected":"store remains","actual":"store cleared",
                "fix":"remove the call","source_matched":true,"source_line":99
            },{
                "path":"store.rs","symbol":"commit","quote":"publish(item);",
                "trigger":"invalid item","actual":"writes early","expected":"reject","fix":"defer",
                "check":"observe the publication count"
            },{
                "path":"store.rs","symbol":"commit","quote":"old_write(item);",
                "trigger":"invalid item","actual":"removed code","expected":"reject","fix":"check"
            }]}"#,
            ),
        };
        (StatusCode::OK, reply)
    })
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let nested = workspace.path().join("component");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(
        nested.join("store.rs"),
        "fn commit() {\n    old_write(item);\n}\n",
    )
    .unwrap();
    for args in [["init", "-q"], ["add", "component/store.rs"]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(workspace.path())
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::write(
        nested.join("store.rs"),
        "fn commit() {\n    publish(item);\n    check(item);\n}\n",
    )
    .unwrap();
    let mut profile = critique_fusion_profile();
    profile.critic_tools.enabled = true;
    profile.critic_tools.max_rounds = 1;
    profile.critic_tools.allowed_roots = vec![nested.display().to_string()];
    let mut config = test_config(upstream);
    config.fusion_profiles = vec![profile];
    let gateway = spawn_gateway_with_config(config).await;
    let mut request = fusion_request();
    request["input"] = json!([{"role":"user","content":format!("Fix retry handling.\n<environment_context><cwd>{}</cwd></environment_context>", nested.display())}]);
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(response.contains("Checked both paths."), "{response}");
    let captured = calls.lock().unwrap();
    assert_eq!(captured.len(), 6);
    let root = captured.last().unwrap();
    let feedback = root["messages"].to_string();
    for needle in [
        "retry on stale data",
        "store.rs:2",
        "validate before publish",
        "no writes",
        "publishes before checking",
        "ghost.rs",
    ] {
        assert!(feedback.contains(needle), "missing {needle} in {feedback}");
    }
    assert_eq!(feedback.matches("source line matched").count(), 1);
    assert_eq!(feedback.matches("added line matched in diff").count(), 1);
    assert!(feedback.contains("observe the publication count"));
    assert!(feedback.contains("Discriminating check: Replay retry on stale data"));
    // The removed `old_write(item);` line is now anchored by the diff itself,
    // so only the ghost quote stays unconfirmed.
    assert_eq!(feedback.matches("source unconfirmed").count(), 1);
    assert_eq!(feedback.matches("removed line matched in diff").count(), 1);
    assert!(!feedback.contains("ghost.rs:99"));
    assert!(!feedback.contains("Verdict: approve"));
    assert!(!root["system"].to_string().contains("publish(item)"));
}

#[tokio::test]
async fn fusion_keeps_review_on_matching_repair_steps_only() {
    let (upstream, calls) = spawn_scripted_fusion_upstream(|model, body, idx| {
        let messages = body["messages"].to_string();
        let response = if model == "panel-a" {
            // A long summary must not displace a finding from the other
            // reviewer on the single permitted continuation.
            custom_text_sse(&json!({
                "verdict":"revise",
                "summary":"repeated context ".repeat(500),
                "findings":[{"trigger":"double retry", "expected":"one commit","actual":"stale totals","fix":"deduplicate"}]
            }).to_string())
        } else if model != "final" {
            custom_text_sse(r#"{"verdict":"revise","issues":["preserve both totals"]}"#)
        } else if idx == 0 {
            custom_text_sse("private first draft")
        } else if !messages.contains("preserve both totals") {
            custom_text_sse("plain response")
        } else if messages.contains("checked twice") {
            custom_text_sse("verified correction")
        } else {
            let id = if messages.contains("checked once") {
                "verify"
            } else {
                "inspect"
            };
            custom_tool_call_sse(id, "exec_command", &json!({"cmd":"make test"}))
        };
        (StatusCode::OK, response)
    })
    .await;
    let mut profile = critique_fusion_profile();
    profile.show_intermediate_results = false;
    let mut config = test_config(upstream);
    config.fusion_profiles = vec![profile];
    config.context.enabled = true;
    let sandbox = tempfile::tempdir().unwrap();
    let gateway = spawn_gateway_with_context(config, &sandbox.path().join("context.db")).await;
    let client = reqwest::Client::new();
    let send = |request: &Value, session: &str| {
        client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("thread-id", session)
            .json(request)
            .send()
    };
    let mut request = fusion_request();
    request["tools"] = coding_tools();
    request["input"] = json!([{"role":"user","content":"Fix totals and verify"}]);
    let first = send(&request, "repair")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        first.contains("inspect") && !first.contains("preserve both totals"),
        "{first}"
    );
    for (id, output, expected) in [
        ("inspect", "checked once", "verify"),
        ("verify", "checked twice", "plain response"),
    ] {
        request["input"].as_array_mut().unwrap().extend([
            json!({"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"make test\"}","call_id":id}),
            json!({"type":"function_call_output","call_id":id,"output":output}),
        ]);
        let other = send(&request, "other").await.unwrap().text().await.unwrap();
        assert!(other.contains("plain response"), "{other}");
        let mut fork = request.clone();
        fork["prompt_cache_key"] = json!("other-workspace");
        let isolated = send(&fork, "repair").await.unwrap().text().await.unwrap();
        assert!(isolated.contains("plain response"), "{isolated}");
        let mut changed = request.clone();
        changed["input"][0]["content"] = json!("Different request");
        let foreign = send(&changed, "repair")
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(foreign.contains("plain response"), "{foreign}");
        let result = send(&request, "repair")
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            result.contains(expected) && !result.contains("preserve both totals"),
            "{result}"
        );
    }
    let replay = send(&request, "repair")
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(replay.contains("plain response"), "{replay}");
    let captured = calls.lock().unwrap();
    assert_eq!(
        captured
            .iter()
            .filter(|call| call["model"] != "final")
            .count(),
        2
    );
    let repaired = captured
        .iter()
        .filter(|call| {
            call["model"] == "final" && call["messages"].to_string().contains("CRITIQUE_FEEDBACK")
        })
        .collect::<Vec<_>>();
    assert_eq!(repaired.len(), 2);
    assert!(repaired[1]["messages"].to_string().contains("checked once"));
    assert!(repaired.iter().skip(1).all(|call| {
        let messages = call["messages"].to_string();
        messages.contains("double retry")
            && messages.contains("preserve both totals")
            && !messages.contains("private first draft")
            && !messages.contains("repeated context")
    }));
}

#[tokio::test]
async fn fusion_critique_excludes_root_family_and_returns_suggestions_to_original_root() {
    let (upstream_url, requests) = spawn_scripted_fusion_upstream(|model, _, idx| {
        let answer = match (model, idx) {
            ("gpt-5.5", 0) => "first version",
            ("gpt-5.5", _) => "final version",
            _ => r#"{"verdict":"approve","issues":[],"suggestions":["consider partial initialization"],"evidence":["state.rs"]}"#,
        };
        (StatusCode::OK, custom_text_sse(answer))
    }).await;
    let mut profile = critique_fusion_profile();
    profile.final_model = "gpt-5.5-custom".to_owned();
    profile.critic_models = vec![
        "gpt-5.6-sol-custom".to_owned(),
        "DeepSeek-V4-Flash-custom".to_owned(),
    ];
    profile.min_successful = 1;
    profile.show_intermediate_results = false;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![profile];
    let gateway = spawn_gateway_with_config(config).await;
    let events = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&fusion_request())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let calls = requests.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|v| v["model"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["gpt-5.5", "DeepSeek-V4-Flash"]
    );
    // Approval without findings short-circuits: no synthesis call, so the
    // suggestion never reaches a root rewrite and the original draft is returned.
    assert!(events.contains("first version"), "{events}");
    assert!(!events.contains("final version"), "{events}");
    assert!(
        !events.contains("response.reasoning_summary_text.delta"),
        "workflow status must not masquerade as model reasoning"
    );
    assert!(!calls.iter().any(|call| {
        call["messages"]
            .to_string()
            .contains("consider partial initialization")
    }));
}

#[tokio::test]
async fn fusion_adaptive_critique_returns_approvals_and_findings_to_the_root_once() {
    let (upstream_url, requests) = spawn_scripted_fusion_upstream(|model, body, call_idx| {
        let prompt = body.to_string();
        match model {
            "final" if prompt.contains("PROBE_ONLY") => (
                StatusCode::OK,
                custom_tool_call_sse("probe", "exec_command", &json!({"cmd":"rtk git status --short --branch; rtk proxy git remote -v; rtk proxy git log -5 --oneline; rtk proxy sed -n '1,195p' desktop/macos/build_app.sh; rtk proxy ls -ld '/Applications/Codex Mixin.app'; rtk proxy pgrep -fl 'codex-mixin' | cut -c1-200; rtk proxy rg --files desktop/macos -g 'AGENTS.md'"})),
            ),
            "panel-a" | "panel-b" if prompt.contains("PROGRESS_ONLY") => (
                StatusCode::OK,
                custom_text_sse("I'll inspect the applied diff and report back."),
            ),
            "panel-a" | "panel-b" if prompt.contains("CUT_SHORT") => (
                StatusCode::OK,
                custom_text_sse(r#"{"verdict":"approve"}"#).replace("end_turn", "max_tokens"),
            ),
            "final" if call_idx == 0 => (StatusCode::OK, custom_text_sse("initial root draft")),
            "final" => (StatusCode::OK, custom_text_sse("revised root answer")),
            "panel-a" | "panel-b" if prompt.contains("NEEDS_REVISION") => (
                StatusCode::OK,
                custom_text_sse(
                    r#"{"verdict":"revise","issues":["lock held across await"],"suggestions":["drop guard before await"],"evidence":["src/runtime/fusion/session.rs"],"summary":"fix lock scope"}"#,
                ),
            ),
            "panel-a" | "panel-b" => (
                StatusCode::OK,
                custom_text_sse(
                    r#"{"verdict":"approve","issues":[],"suggestions":[],"evidence":[],"summary":"solid draft"}"#,
                ),
            ),
            _ => (StatusCode::OK, custom_text_sse("ok")),
        }
    })
    .await;

    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![fusion_profile()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    // The drafting model owns the final response even on unanimous approval.
    let mut hard_request = responses_request();
    hard_request["model"] = json!("auto/default");
    hard_request["tools"] = coding_tools();
    hard_request["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Refactor the concurrency scheduler and distributed state machine across src/runtime/scheduler.rs to eliminate deadlock and race conditions, then verify with cargo test"}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-critique-approve")
        .json(&hard_request)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(body.contains("initial root draft"), "{body}");
    assert!(body.contains("Fusion · Critique Review"), "{body}");
    assert!(
        body.contains("Panel approved; returning root draft"),
        "{body}"
    );
    {
        let captured = requests.lock().unwrap();
        let final_calls = captured.iter().filter(|r| r["model"] == "final").count();
        assert_eq!(
            final_calls, 1,
            "unanimous approval must not spend a second author call"
        );
        assert_eq!(captured.len(), 3, "expected draft and two reviews only");
    }

    // Case B: Critics request revision -> root revises with CRITIQUE_FEEDBACK at tail.
    hard_request["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Refactor the concurrency scheduler and distributed state machine across src/runtime/scheduler.rs to eliminate deadlock and race conditions, then verify with cargo test NEEDS_REVISION"}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-critique-revise")
        .json(&hard_request)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(body.contains("revised root answer"), "{body}");
    assert!(
        body.contains("Revision requested from root model"),
        "{body}"
    );
    {
        let captured = requests.lock().unwrap();
        let turn_b = &captured[3..];
        assert_eq!(
            turn_b.len(),
            4,
            "expected root draft + 2 critics + root revision"
        );
        assert_eq!(turn_b[0]["model"], "final");
        assert_eq!(turn_b[3]["model"], "final");
        assert!(
            !turn_b[3]["system"]
                .to_string()
                .contains("CRITIQUE_FEEDBACK"),
            "critique feedback must stay out of system prompt"
        );
        assert!(
            turn_b[3]["messages"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()
                .to_string()
                .contains("lock held across await")
        );
    }

    let task = hard_request.pointer_mut("/input/0/content/0/text").unwrap();
    *task = json!(format!("{} PROBE_ONLY", task.as_str().unwrap()));
    let body = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-deferred-final-gate")
        .json(&hard_request)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        body.contains("Tool execution step; deferring critics until final answer."),
        "{body}"
    );
    assert!(
        !body.contains("Critique Review"),
        "probe should not wait for critics"
    );
    assert_eq!(requests.lock().unwrap().len(), 8);

    // Follow-up continuation on the deferred turn: once root emits a final answer
    // (no tool calls), the final-answer gate fires Critique with applied edits
    // and command/test outputs in <TURN_EXECUTION_EVIDENCE>.
    let mut final_gate_req = hard_request.clone();
    final_gate_req["input"] = json!([
        {"type":"message","role":"user","content":"Fix parser"},
        {"type":"custom_tool_call","name":"apply_patch","call_id":"edit","input":"*** Begin Patch\n*** Update File: parser.rs\n@@\n-old\n+patched_parser\n*** End Patch"},
        {"type":"custom_tool_call_output","call_id":"edit","output":"Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\nM parser.rs"},
        {"type":"function_call","name":"exec_command","call_id":"test","arguments":"{\"cmd\":\"rtk cargo test\"}"},
        {"type":"function_call_output","call_id":"test","output":"Process running with session ID 71"},
        {"type":"function_call","name":"write_stdin","call_id":"result","arguments":"{\"session_id\":71,\"chars\":\"\"}"},
        {"type":"function_call_output","call_id":"result","output":"Process exited with code 101\nOutput:\nassertion failed: empty_parser"},
        {"type":"custom_tool_call","name":"apply_patch","call_id":"rejected","input":"*** Begin Patch\n*** Update File: parser.rs\n@@\n-old\n+never_applied\n*** End Patch"},
        {"type":"custom_tool_call_output","call_id":"rejected","output":"apply_patch verification failed: context mismatch"},
        {"type":"function_call","name":"edit","call_id":"bad-code","arguments":"{\"content\":\"rejected_by_status\"}"},
        {"type":"function_call_output","call_id":"bad-code","output":"  Process exited with code 101\nOutput:\nwrite failed"},
        {"type":"function_call","name":"write_file","call_id":"bad-json","arguments":"{\"content\":\"rejected_by_json\"}"},
        {"type":"function_call_output","call_id":"bad-json","output":"{\"exit_code\":1,\"error\":\"read-only\"}"}
    ]);
    let body = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-deferred-final-gate")
        .json(&final_gate_req)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("Critique Review"), "{body}");
    {
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 11);
        for req in &captured[9..11] {
            let messages = req["messages"].to_string();
            assert!(
                messages.contains("+patched_parser")
                    && messages.contains("assertion failed: empty_parser")
                    && messages.contains("exec_command: rtk cargo test")
                    && !messages.contains("never_applied")
                    && !messages.contains("rejected_by_status")
                    && !messages.contains("rejected_by_json"),
                "{messages}"
            );
        }
    }

    let task = hard_request.pointer_mut("/input/0/content/0/text").unwrap();
    *task = json!(task.as_str().unwrap().replace("PROBE_ONLY", "CUT_SHORT"));
    let body = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&hard_request)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("No valid reviews (0/2)"), "{body}");
    assert!(body.contains("max_output_tokens"), "{body}");
    assert!(!body.contains("Draft accepted"), "{body}");

    let task = hard_request.pointer_mut("/input/0/content/0/text").unwrap();
    *task = json!(task.as_str().unwrap().replace("CUT_SHORT", "PROGRESS_ONLY"));
    let body = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-critique-no-verdict")
        .json(&hard_request)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("No valid reviews (0/2)"), "{body}");
    assert!(
        !body.contains("Revision requested from root model"),
        "{body}"
    );
}

#[tokio::test]
async fn fusion_sticky_root_preserves_cache_and_keeps_tool_continuations_on_active_root() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![fusion_profile()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    // Session A: Turn 1 starts on fast_model (routine). Tool continuation MUST stay on fast_model!
    let mut routine = responses_request();
    routine["model"] = json!("auto/default");
    routine["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"explain this error"}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-fast-sticky")
        .json(&routine)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.text().await.unwrap();
    assert_eq!(requests.lock().unwrap().last().unwrap()["model"], "panel-a");

    let mut continuation = responses_request();
    continuation["model"] = json!("auto/default");
    continuation["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"explain this error"}]},
        {"type":"function_call","call_id":"call_1","name":"exec_command","arguments":"{\"cmd\":\"pwd\"}"},
        {"type":"function_call_output","call_id":"call_1","output":"/tmp"}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-fast-sticky")
        .json(&continuation)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.text().await.unwrap();
    assert_eq!(
        requests.lock().unwrap().last().unwrap()["model"],
        "panel-a",
        "tool continuation must stay on the session's active root model to preserve prompt cache"
    );

    // Session B: Turn 1 runs on strong final_model (complex conversational prompt).
    let mut complex = responses_request();
    complex["model"] = json!("auto/default");
    complex["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Design a distributed architecture migration plan to eliminate deadlock and race condition bottlenecks across our protocol state machine."}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-strong-sticky")
        .json(&complex)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.text().await.unwrap();
    assert_eq!(requests.lock().unwrap().last().unwrap()["model"], "final");

    // Turn 2 on Session B: routine follow-up MUST keep warm final_model instead of cold-switching.
    let mut followup = responses_request();
    followup["model"] = json!("auto/default");
    followup["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Design a distributed architecture migration plan..."}]},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Here is the plan."}]},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"thanks, summarize the first bullet"}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-strong-sticky")
        .json(&followup)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(body.contains("sticky cache"), "{body}");
    assert_eq!(requests.lock().unwrap().last().unwrap()["model"], "final");
}

#[tokio::test]
async fn fusion_health_aware_fallback_skips_unhealthy_models() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![fusion_profile()];

    // Write a real plugin HealthRecord under an isolated config dir so AppState
    // loads it through the production HealthStore pipeline.
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let plugin_root = dir.path().join("native-plugins");
    codex_mixin::plugin_host::upsert_health_records(
        &plugin_root,
        &[codex_mixin::plugin::HealthRecord {
            plugin_id: "model-health-observer".to_owned(),
            provider_id: "custom".to_owned(),
            model_id: "panel-a".to_owned(),
            status: codex_mixin::plugin::HealthStatus::RateLimited,
            confidence: 1.0,
            summary: "429 rate limited".to_owned(),
            fingerprint_score: None,
            signals: vec!["http_429".to_owned()],
            updated_at_ms: 1,
            expires_at_ms: 0,
        }],
    )
    .unwrap();
    let config_str = config_path.to_string_lossy().into_owned();
    let state = AppState::with_env_lookup(config, move |name| {
        if name == "CODEX_GATEWAY_CONFIG" {
            Some(config_str.clone())
        } else {
            None
        }
    })
    .unwrap();
    let gateway_url = spawn_router(router(state)).await;
    let client = reqwest::Client::new();

    // Verifiable coding turn would normally choose Cascade(panel-a -> judge -> final),
    // but panel-a is unhealthy, so Fusion degrades directly to healthy Single(final).
    let mut request = responses_request();
    request["model"] = json!("auto/default");
    request["tools"] = coding_tools();
    request["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"fix the bug in src/parser.rs and run cargo test"}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("fell back to healthy single final-custom"),
        "{body}"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0]["model"], "final");
    assert!(
        !captured.iter().any(|r| r["model"] == "panel-a"),
        "unhealthy fast model must be skipped before sending upstream"
    );
}

#[tokio::test]
async fn fusion_policy_validation_and_legacy_config_auto_upgrade() {
    // Reject invalid policy fields at validation time.
    let mut bad_score = critique_fusion_profile();
    bad_score.policy.as_mut().unwrap().cascade_accept_score = 6;
    assert!(bad_score.validate().is_err());

    let mut bad_effort = critique_fusion_profile();
    bad_effort.policy.as_mut().unwrap().rules[0].root_effort = Some("turbo".to_owned());
    assert!(bad_effort.validate().is_err());

    let mut bad_version = critique_fusion_profile();
    bad_version.policy.as_mut().unwrap().version = 99;
    assert!(bad_version.validate().is_err());

    let mut missing_catchall = critique_fusion_profile();
    missing_catchall.policy.as_mut().unwrap().rules[0].min_complexity = Some(80);
    assert!(
        missing_catchall.validate().is_err(),
        "custom policy without an unconditional final fallback rule must be rejected"
    );

    // Legacy config JSON using `panel_models` / `panel_tools` and lacking `effort` auto-upgrades cleanly.
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let providers = test_config("http://127.0.0.1:19999".to_owned()).providers;
    let legacy_json = json!({
        "config_version": 2,
        "gateway_bind": "127.0.0.1:18080",
        "providers": providers,
        "fusion_profiles": [
            {
                "id": "legacy",
                "mode": "orchestration",
                "panel_models": ["panel-a-custom", "panel-b-custom"],
                "judge_model": "judge-custom",
                "final_model": "final-custom",
                "min_successful": 2,
                "max_completion_tokens": 2048,
                "timeout_ms": 120000,
                "show_intermediate_results": true,
                "panel_tools": {
                    "enabled": false,
                    "max_rounds": 8,
                    "max_calls_per_model": 32
                }
            },
            {
                "id": "v2-auto-fast",
                "mode": "orchestration",
                "effort": "standard",
                "critic_models": ["panel-a-custom", "panel-b-custom"],
                "judge_model": "judge-custom",
                "final_model": "final-custom",
                "min_successful": 1,
                "max_completion_tokens": 2048,
                "timeout_ms": 120000,
                "show_intermediate_results": true
            }
        ]
    });
    std::fs::write(&config_path, legacy_json.to_string()).unwrap();
    let loaded = codex_mixin::config::load_stored_config_from_path(&config_path)
        .unwrap()
        .expect("legacy config must load");
    assert_eq!(loaded.fusion_profiles.len(), 2);
    let upgraded = &loaded.fusion_profiles[0];
    assert_eq!(upgraded.effort, FusionEffort::High);
    assert_eq!(upgraded.fast_model.as_deref(), Some("panel-a-custom"));
    assert_eq!(
        upgraded.critic_models,
        vec!["panel-a-custom".to_owned(), "panel-b-custom".to_owned()]
    );
    assert_eq!(upgraded.critic_tools.max_rounds, 8);
    assert_eq!(upgraded.critic_tools.max_calls_per_model, 32);
    assert!(upgraded.validate().is_ok());

    let auto_fast = &loaded.fusion_profiles[1];
    assert_eq!(auto_fast.effort, FusionEffort::Standard);
    assert_eq!(
        auto_fast.fast_model, None,
        "explicit v2 profile with Auto fast_model must stay None across reloads"
    );
    assert!(auto_fast.validate().is_ok());
}

#[tokio::test]
async fn fusion_critique_policy_runs_on_every_user_turn_then_routes_tool_continuations_to_final() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![critique_fusion_profile()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    let models: Value = client
        .get(format!("{gateway_url}/v1/models"))
        .bearer_auth("gateway-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let fusion_model = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "auto/default")
        .unwrap();
    assert_eq!(fusion_model["display_name"], "auto/default");

    let mut request = fusion_request();
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response_body = response.text().await.unwrap();
    assert!(response_body.contains("response.output_text.delta"));
    let mut encoded = response_body.into_bytes();
    let events = drain_events(&mut encoded);
    let detail_items = events
        .iter()
        .filter(|event| event.event.as_deref() == Some("response.output_item.done"))
        .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
        .filter(|event| {
            event["item"]["type"] == "message"
                && event["item"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("## Fusion · "))
        })
        .collect::<Vec<_>>();
    assert_eq!(detail_items.len(), 1);
    let critique_results = detail_items[0]["item"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(critique_results.starts_with("## Fusion · Critique Review"));
    assert!(critique_results.contains("| # | Critic Model | Verdict | Review |"));
    assert!(critique_results.contains("<code>panel-a-custom</code>"));
    assert!(critique_results.contains("<code>panel-b-custom</code>"));
    assert_eq!(critique_results.matches("<details>").count(), 2);
    let completed = events
        .into_iter()
        .find(|event| event.event.as_deref() == Some("response.completed"))
        .unwrap();
    let completed: Value = serde_json::from_str(&completed.data).unwrap();
    assert_eq!(completed["response"]["model"], "auto/default");
    assert_eq!(completed["response"]["output"][0]["type"], "message");
    assert_eq!(completed["response"]["output"][1]["type"], "message");

    let first_turn_requests = requests.lock().unwrap().clone();
    assert_eq!(first_turn_requests.len(), 4);
    let mut models = first_turn_requests
        .iter()
        .map(|request| request["model"].as_str().unwrap())
        .collect::<Vec<_>>();
    models.sort_unstable();
    assert_eq!(models, ["final", "final", "panel-a", "panel-b"]);
    let final_revision = first_turn_requests.last().unwrap();
    assert_eq!(final_revision["model"], "final");
    assert!(
        !final_revision["system"]
            .to_string()
            .contains("CRITIQUE_FEEDBACK"),
        "critique feedback must stay out of the system prompt"
    );

    request["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"run a tool"}]},
        {"type":"function_call","call_id":"call_1","name":"exec_command","arguments":"{\"cmd\":\"pwd\"}"},
        {"type":"function_call_output","call_id":"call_1","output":"/tmp"}
    ]);
    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let continuation_body = response.text().await.unwrap();
    assert!(!continuation_body.contains("response.reasoning_summary_text.delta"));
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 5);
    assert_eq!(captured.last().unwrap()["model"], "final");
}

fn panel_a_schedule() -> FusionProfile {
    let mut profile = fusion_profile();
    profile.mode = FusionMode::TimeRotation;
    profile.time_routes = vec![
        FusionTimeRoute {
            start_minute: 0,
            end_minute: 720,
            model: "panel-a-custom".to_owned(),
        },
        FusionTimeRoute {
            start_minute: 720,
            end_minute: 0,
            model: "panel-a-custom".to_owned(),
        },
    ];
    profile
}

async fn assert_schedule_terminal(gateway: &str, alias: &str, event_name: &str) {
    let mut request = fusion_request();
    request["model"] = json!(alias);
    let mut bytes = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec();
    let terminal = drain_events(&mut bytes).pop().unwrap();
    assert_eq!(terminal.event.as_deref(), Some(event_name));
    let payload: Value = serde_json::from_str(&terminal.data).unwrap();
    assert_eq!(payload["response"]["model"], alias);
    assert!(!terminal.data.contains("private upstream body"));
}

#[tokio::test]
async fn fusion_time_rotation_routes_directly_to_the_active_model() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![panel_a_schedule()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&fusion_request())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response_body = response.text().await.unwrap();
    assert!(!response_body.contains("Fusion · Critique Review"));

    // MiniMax exports slash-bearing virtual models in the same flat form as
    // provider models. Its chosen model must survive the round trip.
    let alias = format!(
        "mixin-flat-v1-{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("auto/default")
    );
    for path in ["chat/completions", "messages"] {
        let response = client
            .post(format!("{gateway_url}/v1/{path}"))
            .bearer_auth("gateway-key")
            .json(&json!({
                "model":alias, "messages":[{"role":"user","content":"hello"}],
                "max_tokens":64, "stream":false
            }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body["model"], alias, "{path}: {body}");
    }
    assert_schedule_terminal(&gateway_url, &alias, "response.completed").await;
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 4);
    assert!(captured.iter().all(|body| body["model"] == "panel-a"));
}

#[tokio::test]
async fn schedule_keeps_the_client_model_when_responses_reports_a_snapshot() {
    let flat = |model| {
        format!(
            "mixin-flat-v1-{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(model)
        )
    };
    let alias = flat("auto/default");
    let direct = flat("org/model-custom");
    let official = flat("auto/official");
    let cases = [
        (
            true,
            "completed",
            "panel-a-v2",
            alias.as_str(),
            alias.as_str(),
        ),
        (false, "completed", "panel-a", &alias, &alias),
        (true, "failed", "panel-a-v2", &alias, &alias),
        (false, "failed", "panel-a-v2", &alias, &alias),
        (true, "incomplete", "panel-a-v2", &alias, &alias),
        (false, "incomplete", "panel-a-v2", &alias, &alias),
        (
            false,
            "completed",
            "panel-a-v2",
            "auto/default",
            "auto/default",
        ),
        (
            true,
            "completed",
            "panel-a-v2",
            "panel-a-custom",
            "panel-a-v2",
        ),
        (false, "completed", "org/model-v2", &direct, "org/model-v2"),
        (false, "completed", "gpt-5.6-sol-v2", &official, &official),
    ];
    let replies = cases.map(|(named, status, reported, _, _)| (named, status, reported));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let upstream = spawn_router(Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let index = {
                let mut requests = seen.lock().unwrap();
                requests.push(body["model"].clone());
                requests.len() - 1
            };
            async move {
                let (named, terminal, reported) = replies[index];
                let mut wire = String::new();
                for phase in ["created", "in_progress", terminal] {
                    let kind = format!("response.{phase}");
                    if named {
                        wire.push_str(&format!("event: {kind}\n"));
                    }
                    let mut event = json!({"type":kind,"response":{
                        "id":"resp_1","model":reported,"status":phase,"output":[],
                        "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}
                    }});
                    if terminal == "incomplete" && phase == "in_progress" {
                        event["response"].as_object_mut().unwrap().remove("model");
                    }
                    wire.push_str(&format!("data: {event}\n\n"));
                }
                ([(header::CONTENT_TYPE, "text/event-stream")], wire)
            }
        }),
    ))
    .await;
    let (mut config, _, _, _home) = mock_official_gateway_config(
        OfficialWebSocketBehavior::PersistentWithoutTerminalOutput,
        Duration::from_secs(5),
    )
    .await;
    config.official_responses_url = format!("{upstream}/v1/responses");
    config.providers[0].base_url = upstream;
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    config.providers[0].cached_models.push(ProviderModel {
        id: "org/model".to_owned(),
        ..Default::default()
    });
    config.providers[0]
        .selected_models
        .push("org/model".to_owned());
    let mut official_schedule = panel_a_schedule();
    official_schedule.id = "official".to_owned();
    for route in &mut official_schedule.time_routes {
        route.model = "official:gpt-5.6-sol".to_owned();
    }
    config.fusion_profiles = vec![panel_a_schedule(), official_schedule];
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let send = |id: &str| {
        let mut request = fusion_request();
        request["model"] = json!(id);
        client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&request)
            .send()
    };
    for (named, terminal, _, id, expected) in cases {
        let response = send(id).await.unwrap().error_for_status().unwrap();
        let mut bytes = response.bytes().await.unwrap().to_vec();
        let events = drain_events(&mut bytes);
        assert_eq!(events.len(), 3);
        for (event, phase) in events.iter().zip(["created", "in_progress", terminal]) {
            let body: Value = serde_json::from_str(&event.data).unwrap();
            assert_eq!(body["type"], format!("response.{phase}"));
            assert_eq!(
                body["response"]["model"], expected,
                "{id} named={named}: {body}"
            );
            assert_eq!(body["response"]["usage"]["total_tokens"], 5);
        }
    }
    let unknown = send(&flat("auto/missing")).await.unwrap();
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
    let sent = calls.lock().unwrap();
    assert_eq!(sent.len(), cases.len());
    assert!(sent[..sent.len() - 2].iter().all(|m| m == "panel-a"));
    assert_eq!(&sent[sent.len() - 2..], ["org/model", "gpt-5.6-sol"]);
}

#[tokio::test]
async fn flat_schedule_ws_distinguishes_upstream_failure_from_cross_profile_replay() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let upstream = spawn_router(Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            seen.lock().unwrap().push(body["model"].clone());
            async move {
                if body["input"].as_array().unwrap().last().unwrap()["type"]
                    == "function_call_output"
                {
                    return (StatusCode::SERVICE_UNAVAILABLE, "private failure").into_response();
                }
                let event = json!({"type":"response.completed","response":{
                    "id":"resp_tool","model":"panel-a-v2","status":"completed","output":[{
                        "type":"function_call","id":"fc_1","call_id":"call_1",
                        "name":"read_file","arguments":"{}","status":"completed"
                    }]
                }});
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {event}\n\n"),
                )
                    .into_response()
            }
        }),
    ))
    .await;
    let mut config = test_config(upstream);
    config.providers[0].protocol = ProviderProtocol::OpenAiResponses;
    config.providers[0].api_path = "/v1/responses".to_owned();
    let mut other = panel_a_schedule();
    other.id = "other".to_owned();
    config.fusion_profiles = vec![panel_a_schedule(), other];
    let gateway = spawn_gateway_with_config(config).await;
    let ws = gateway.replacen("http://", "ws://", 1);
    let mut request = format!("{ws}/v1/responses").into_client_request().unwrap();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    let alias = format!(
        "mixin-flat-v1-{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("auto/default")
    );
    let output = json!({"type":"function_call_output","call_id":"call_1","output":"ok"});
    let first =
        json!({"type":"response.create","model":alias,"input":[{"role":"user","content":"read"}]});
    for next in ["auto/other", alias.as_str()] {
        socket
            .send(WsMessage::Text(first.to_string().into()))
            .await
            .unwrap();
        let frames = websocket_response_frames(&mut socket).await;
        let completed: Value = serde_json::from_str(frames.last().unwrap()).unwrap();
        assert_eq!(completed["response"]["output"][0]["call_id"], "call_1");
        let second = json!({"type":"response.create","model":next,
            "previous_response_id":completed["response"]["id"],"input":[output]});
        socket
            .send(WsMessage::Text(second.to_string().into()))
            .await
            .unwrap();
        let frames = websocket_response_frames(&mut socket).await;
        let failed: Value = serde_json::from_str(frames.last().unwrap()).unwrap();
        assert_eq!(failed["type"], "response.failed");
        if next != alias {
            assert_eq!(failed["error"]["type"], "invalid_request_error");
            assert_eq!(calls.lock().unwrap().len(), 1);
            continue;
        }
        assert_eq!(failed["response"]["model"], alias, "{failed}");
        assert_eq!(failed["error"]["type"], "server_error");
        assert!(!failed.to_string().contains("private failure"));
        let response = reqwest::Client::new()
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&json!({"model":alias,"stream":true,"input":[
                first["input"][0],completed["response"]["output"][0],output
            ]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    assert_eq!(*calls.lock().unwrap(), ["panel-a"; 4]);
}

#[tokio::test]
async fn flat_schedule_keeps_its_own_routing_on_failure() {
    let (upstream, requests) = spawn_scripted_fusion_upstream(|_, _, _| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "private upstream body".to_owned(),
        )
    })
    .await;
    let mut config = test_config(upstream);
    config.fusion_profiles = vec![panel_a_schedule()];
    config.failover_routes = vec![FailoverRoute {
        source: "panel-a-custom".to_owned(),
        fallbacks: vec!["panel-b-custom".to_owned()],
        ..Default::default()
    }];
    let gateway = spawn_gateway_with_config(config).await;
    let alias = format!(
        "mixin-flat-v1-{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("auto/default")
    );
    assert_schedule_terminal(&gateway, &alias, "response.failed").await;
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0]["model"], "panel-a");
}

#[tokio::test]
async fn fusion_can_hide_intermediate_results() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut profile = critique_fusion_profile();
    profile.show_intermediate_results = false;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![profile];
    let gateway_url = spawn_gateway_with_config(config).await;
    let request = fusion_request();

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut encoded = response.bytes().await.unwrap().to_vec();
    let events = drain_events(&mut encoded);
    assert!(!events.iter().any(|event| {
        serde_json::from_str::<Value>(&event.data)
            .ok()
            .and_then(|event| {
                event["item"]["content"][0]["text"]
                    .as_str()
                    .map(str::to_owned)
            })
            .is_some_and(|text| text.starts_with("## Fusion · "))
    }));
    let final_message = events
        .iter()
        .filter(|event| event.event.as_deref() == Some("response.output_item.done"))
        .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
        .find(|event| event["item"]["type"] == "message")
        .unwrap();
    assert_eq!(final_message["output_index"], 0);
    let completed = events
        .iter()
        .find(|event| event.event.as_deref() == Some("response.completed"))
        .unwrap();
    let completed: Value = serde_json::from_str(&completed.data).unwrap();
    assert_eq!(completed["response"]["output"].as_array().unwrap().len(), 1);
    assert_eq!(requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn fusion_critics_run_concurrently() {
    let (upstream_url, requests, max_active) =
        spawn_fusion_mock_upstream(Some(Arc::new(tokio::sync::Barrier::new(2))), Vec::new()).await;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![critique_fusion_profile()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let request = fusion_request();

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = tokio::time::timeout(Duration::from_secs(15), response.text())
        .await
        .expect("Fusion critic requests must overlap")
        .unwrap();
    assert!(body.contains("response.completed"), "{body}");
    assert_eq!(max_active.load(Ordering::SeqCst), 2);
    let final_calls = requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request["model"] == "final")
        .count();
    assert_eq!(
        final_calls, 2,
        "root draft and revision must run around concurrent critics"
    );
}

#[tokio::test]
async fn fusion_routes_models_across_official_and_upstream_providers() {
    let (upstream_url, upstream_requests) = spawn_mock_upstream(MockMode::Text).await;
    let official_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = official_requests.clone();
    let official_url = spawn_router(Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            async move {
                captured.lock().unwrap().push(body.clone());
                let model = body["model"].as_str().unwrap_or("gpt-5.6-sol");
                let output = "official result";
                let item = json!({
                    "id":"msg_official",
                    "type":"message",
                    "status":"completed",
                    "role":"assistant",
                    "content":[{"type":"output_text","text":output,"annotations":[]}]
                });
                // Native Responses can mix an unphased answer with a probe.
                // The substantive message must still reach the critic.
                let probe = json!({"id":"fc_probe","type":"function_call","status":"completed",
                    "name":"exec_command","arguments":"{\"cmd\":\"pwd\"}","call_id":"call_1"});
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(format!(
                        "event: response.output_item.done\ndata: {}\n\nevent: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
                        json!({
                            "type":"response.output_item.done",
                            "output_index":0,
                            "item":item
                        }),
                        json!({"type":"response.output_item.done","output_index":1,"item":probe}),
                        json!({
                            "type":"response.completed",
                            "response":{
                                "id":"resp_official",
                                "object":"response",
                                "status":"completed",
                                "model":model,
                                "output":[],
                                "usage":null
                            }
                        })
                    )))
                    .unwrap()
            }
        }),
    ))
    .await;
    let mut config = test_config(upstream_url);
    configure_baidu_policy(&mut config);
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
    config.fusion_profiles = vec![FusionProfile {
        id: "mixed".to_owned(),
        mode: Default::default(),
        effort: FusionEffort::High,
        fast_model: Some("panel-a-custom".to_owned()),
        time_routes: Vec::new(),
        critic_models: vec![
            "official:gpt-5.6-sol".to_owned(),
            "panel-a-custom".to_owned(),
        ],
        judge_model: "judge-custom".to_owned(),
        final_model: "official:gpt-5.6-sol".to_owned(),
        policy: Some(critique_policy()),
        min_successful: 1,
        max_completion_tokens: 2048,
        timeout_ms: 300_000,
        show_intermediate_results: true,
        critic_tools: CriticToolsConfig {
            enabled: false,
            ..CriticToolsConfig::default()
        },
    }];
    let gateway_url = spawn_gateway_with_config(config).await;
    let mut request = fusion_request();
    request["model"] = json!("auto/mixed");
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("official result"));
    assert!(body.contains("Critique Review"), "{body}");
    let upstream_models = upstream_requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request["model"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(upstream_models, ["panel-a"]);
    {
        let official = official_requests.lock().unwrap();
        assert_eq!(official.len(), 2);
        assert!(
            official
                .iter()
                .all(|request| request["model"] == "gpt-5.6-sol")
        );
        assert!(official.iter().all(|request| request["store"] == false));
        assert!(
            official
                .iter()
                .all(|request| request.get("max_output_tokens").is_none())
        );
        assert!(official[0].get("text").is_none());
        assert!(official[1].to_string().contains("CRITIQUE_FEEDBACK"));
    }

    request["input"] = json!([
        {"type":"function_call","call_id":"call_1","name":"exec_command","arguments":"{\"cmd\":\"pwd\"}"},
        {"type":"function_call_output","call_id":"call_1","output":"/tmp"}
    ]);
    let continuation = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(continuation.status(), StatusCode::OK);
    assert!(continuation.text().await.unwrap().contains("auto/mixed"));
    assert_eq!(official_requests.lock().unwrap().len(), 3);
    assert_eq!(upstream_requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn fusion_degrades_on_partial_and_total_critic_failure() {
    let (upstream_url, requests, _) = spawn_fusion_mock_upstream(None, vec!["panel-b"]).await;
    let mut partial_profile = critique_fusion_profile();
    partial_profile.min_successful = 1;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![partial_profile];
    let gateway_url = spawn_gateway_with_config(config).await;
    let request = fusion_request();
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("response.completed"));
    assert!(
        body.contains("Revision requested from root model"),
        "{body}"
    );
    assert_eq!(
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|body| body["model"] == "final")
            .count(),
        2
    );

    let (upstream_url, requests, _) =
        spawn_fusion_mock_upstream(None, vec!["panel-a", "panel-b"]).await;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![critique_fusion_profile()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("Critique below minimum"), "{body}");
    assert!(body.contains("No valid reviews (0/2)"), "{body}");
    assert!(!body.contains("Draft accepted"), "{body}");
    assert!(body.contains("response.completed"));
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 3);
    assert_eq!(
        captured
            .iter()
            .filter(|body| body["model"] == "final")
            .count(),
        1
    );
}

#[tokio::test]
async fn fusion_critic_tool_loop_stops_at_round_limit() {
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let app = Router::new()
        .route(
            "/v1/messages",
            post(
                |State(requests): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    let model = body["model"].as_str().unwrap_or_default().to_owned();
                    requests.lock().unwrap().push(body);
                    let payload = if model == "panel-a" {
                        tool_sse("read_file", json!({"path":"input.txt"}))
                    } else {
                        text_sse()
                    };
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(payload))
                        .unwrap()
                },
            ),
        )
        .with_state(requests.clone());
    let upstream_url = spawn_router(app).await;
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("input.txt"), "tool input").unwrap();
    let mut profile = critique_fusion_profile();
    profile.critic_models = vec!["panel-a-custom".to_owned()];
    profile.min_successful = 1;
    profile.critic_tools.enabled = true;
    profile.critic_tools.max_rounds = 1;
    profile.critic_tools.allowed_roots = vec![workspace.path().display().to_string()];
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![profile];
    let gateway_url = spawn_gateway_with_config(config).await;
    let mut request = fusion_request();
    request["input"][1]["content"][0]["text"] = json!(format!(
        "inspect the file\n<environment_context><cwd>{}</cwd></environment_context>",
        workspace.path().display()
    ));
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
    let captured = requests.lock().unwrap();
    assert_eq!(captured[0]["model"], "final");
    let critic_requests = captured
        .iter()
        .filter(|request| request["model"] == "panel-a")
        .collect::<Vec<_>>();
    assert_eq!(critic_requests.len(), 2);
    assert!(
        critic_requests[1]
            .to_string()
            .contains("tool budget is exhausted")
    );
}

fn custom_tool_call_sse(call_id: &str, name: &str, args: &Value) -> String {
    let args_json = serde_json::to_string(&args.to_string()).unwrap();
    format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_{call_id}\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"mock\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{{\"input_tokens\":10,\"output_tokens\":0}}}}}}\n\n\
event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{call_id}\",\"name\":\"{name}\",\"input\":{{}}}}}}\n\n\
event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{args_json}}}}}\n\n\
event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"tool_use\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":12}}}}\n\n\
event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    )
}

fn openai_chat_length_sse(text: &str) -> String {
    let chunk = json!({
        "id": "chatcmpl_trunc",
        "object": "chat.completion.chunk",
        "model": "mock",
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": text},
            "finish_reason": null
        }]
    });
    let done = json!({
        "id": "chatcmpl_trunc",
        "object": "chat.completion.chunk",
        "model": "mock",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "length"
        }]
    });
    format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
}

fn openai_chat_text_sse(text: &str) -> String {
    let chunk = json!({
        "id": "chatcmpl_ok",
        "object": "chat.completion.chunk",
        "model": "mock",
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": text},
            "finish_reason": null
        }]
    });
    let done = json!({
        "id": "chatcmpl_ok",
        "object": "chat.completion.chunk",
        "model": "mock",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }]
    });
    format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
}

#[tokio::test]
async fn fusion_interleaved_and_sessionless_tool_continuations_return_to_originating_model() {
    let (upstream_url, requests) = spawn_scripted_fusion_upstream(|model, body, _idx| {
        let prompt = body.to_string();
        if prompt.contains("tool_result") {
            return (StatusCode::OK, custom_text_sse("continuation done"));
        }
        if model == "panel-a" && prompt.contains("distributed architecture") {
            return (StatusCode::OK, custom_text_sse("architecture draft"));
        }
        match model {
            "panel-a" => (
                StatusCode::OK,
                custom_tool_call_sse("call_from_fast", "exec_command", &json!({"cmd": "ls"})),
            ),
            "final" => (
                StatusCode::OK,
                custom_tool_call_sse("call_from_strong", "exec_command", &json!({"cmd": "pwd"})),
            ),
            _ => (StatusCode::OK, custom_text_sse("ok")),
        }
    })
    .await;

    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![fusion_profile()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    // Turn A in shared session runs on fast model (`panel-a`) and emits `call_from_fast`.
    let mut turn_a = responses_request();
    turn_a["model"] = json!("auto/default");
    turn_a["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"explain ls output"}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-interleaved")
        .json(&turn_a)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.text().await.unwrap();
    assert_eq!(requests.lock().unwrap().last().unwrap()["model"], "panel-a");

    // Turn B in the SAME session escalates to strong model (`final`) and emits `call_from_strong`,
    // overwriting the session's latest sticky root to `final`.
    let mut turn_b = responses_request();
    turn_b["model"] = json!("auto/default");
    turn_b["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Design a distributed architecture migration plan to eliminate deadlock and race condition bottlenecks across our protocol state machine."}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-interleaved")
        .json(&turn_b)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.text().await.unwrap();
    assert_eq!(requests.lock().unwrap().last().unwrap()["model"], "final");

    // Interleaved continuation for Turn A's `call_from_fast` MUST still route back to `panel-a`.
    let cont_a = json!({
        "model": "auto/default",
        "stream": true,
        "input": [
            {"type":"function_call","call_id":"call_from_fast","name":"exec_command","arguments":"{\"cmd\":\"ls\"}"},
            {"type":"function_call_output","call_id":"call_from_fast","output":"file.rs"}
        ]
    });
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-interleaved")
        .json(&cont_a)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.text().await.unwrap();
    assert_eq!(
        requests.lock().unwrap().last().unwrap()["model"],
        "panel-a",
        "interleaved continuation must route back to the model that emitted call_from_fast"
    );

    // Sessionless delta continuation (no x-session-id, only tool output) MUST still resolve `call_from_fast` -> `panel-a` and `call_from_strong` -> `final`.
    let cont_a_no_session = json!({
        "model": "auto/default",
        "stream": true,
        "input": [
            {"type":"function_call_output","call_id":"call_from_fast","output":"file.rs"}
        ]
    });
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&cont_a_no_session)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.text().await.unwrap();
    assert_eq!(
        requests.lock().unwrap().last().unwrap()["model"],
        "panel-a",
        "sessionless tool continuation must route by call_id owner"
    );

    let cont_b_no_session = json!({
        "model": "auto/default",
        "stream": true,
        "input": [
            {"type":"function_call_output","call_id":"call_from_strong","output":"/work"}
        ]
    });
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&cont_b_no_session)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.text().await.unwrap();
    assert_eq!(
        requests.lock().unwrap().last().unwrap()["model"],
        "final",
        "sessionless tool continuation must route back to final for call_from_strong"
    );
}

#[tokio::test]
async fn fusion_truncated_draft_escalates_in_cascade_and_preserves_incomplete_on_replay() {
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured_ref = Arc::clone(&requests);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let captured_ref = Arc::clone(&captured_ref);
            async move {
                let model = body["model"].as_str().unwrap_or_default().to_owned();
                let prompt = body.to_string();
                captured_ref.lock().unwrap().push(body);
                let (status, payload) = match model.as_str() {
                    "panel-a" | "panel-b" if prompt.contains("CRITIQUE_TRUNC") => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "critic unavailable".to_owned(),
                    ),
                    "panel-a" => (
                        StatusCode::OK,
                        openai_chat_length_sse("partial truncated draft"),
                    ),
                    "final" if prompt.contains("CRITIQUE_TRUNC") => (
                        StatusCode::OK,
                        openai_chat_length_sse("truncated root draft"),
                    ),
                    "final" => (
                        StatusCode::OK,
                        openai_chat_text_sse("complete repaired answer"),
                    ),
                    _ => (StatusCode::OK, openai_chat_text_sse("unexpected")),
                };
                if !status.is_success() {
                    return (status, payload).into_response();
                }
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(payload))
                    .unwrap()
            }
        }),
    );
    let upstream_url = spawn_router(app).await;

    let mut config = test_config(upstream_url);
    config.providers[0].protocol = ProviderProtocol::OpenAiChat;
    config.providers[0].api_path = "/v1/chat/completions".to_owned();
    config.fusion_profiles = vec![fusion_profile()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    // 1. Cascade: fast draft ends with `finish_reason: "length"` (response.incomplete) -> MUST escalate to final without accepting or calling judge.
    let mut cascade_req = responses_request();
    cascade_req["model"] = json!("auto/default");
    cascade_req["tools"] = coding_tools();
    cascade_req["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"fix the bug in src/parser.rs and run cargo test"}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-trunc-cascade")
        .json(&cascade_req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(body.contains("was truncated; escalating"), "{body}");
    assert!(body.contains("complete repaired answer"), "{body}");
    assert!(body.contains("event: response.completed"), "{body}");
    {
        let captured = requests.lock().unwrap();
        let models: Vec<&str> = captured
            .iter()
            .map(|r| r["model"].as_str().unwrap())
            .collect();
        assert_eq!(models, ["panel-a", "final"]);
    }

    // 2. Critique: root draft is truncated and all critics fail -> replayed stream MUST preserve `response.incomplete` and `max_output_tokens`.
    let mut critique_req = responses_request();
    critique_req["model"] = json!("auto/default");
    critique_req["tools"] = coding_tools();
    critique_req["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Refactor the concurrency scheduler and distributed state machine across src/runtime/scheduler.rs to eliminate deadlock and race conditions, then verify with cargo test CRITIQUE_TRUNC"}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "sess-trunc-critique")
        .json(&critique_req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(body.contains("truncated root draft"), "{body}");
    assert!(
        body.contains("event: response.incomplete"),
        "replayed truncated draft must emit response.incomplete, not response.completed: {body}"
    );
    assert!(
        !body.contains("event: response.completed"),
        "truncated draft must never be rewritten to response.completed: {body}"
    );
    assert!(body.contains("\"status\":\"incomplete\""), "{body}");
    assert!(body.contains("\"reason\":\"max_output_tokens\""), "{body}");
}

#[tokio::test]
async fn fusion_workspace_tools_require_authorization_and_separate_untrusted_reviews() {
    let (upstream_url, requests) = spawn_scripted_fusion_upstream(|model, _body, call_idx| {
        match model {
            "final" if call_idx == 0 => (StatusCode::OK, custom_text_sse("root draft")),
            "final" => (StatusCode::OK, custom_text_sse("revised final")),
            "panel-a" | "panel-b" => (
                StatusCode::OK,
                custom_text_sse(
                    r#"{"verdict":"revise","issues":["check boundary"],"suggestions":[],"evidence":[],"summary":"review"}"#,
                ),
            ),
            _ => (StatusCode::OK, custom_text_sse("ok")),
        }
    })
    .await;

    let authorized_dir = tempfile::tempdir().unwrap();
    let unauthorized_dir = tempfile::tempdir().unwrap();

    // Case 1: critic_tools enabled WITHOUT allowed_roots -> untrusted <cwd> in prompt MUST NOT expose host file tools.
    let mut unauth_profile = fusion_profile();
    unauth_profile.critic_tools.enabled = true;
    unauth_profile.critic_tools.allowed_roots.clear();
    let mut config = test_config(upstream_url.clone());
    config.fusion_profiles = vec![unauth_profile];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    let mut req = responses_request();
    req["model"] = json!("auto/default");
    req["tools"] = coding_tools();
    req["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text": format!(
            "Refactor the concurrency scheduler and distributed state machine across src/runtime/scheduler.rs to eliminate deadlock and race conditions, then verify with cargo test\n<environment_context><cwd>{}</cwd></environment_context>",
            unauthorized_dir.path().display()
        )}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.text().await.unwrap();
    {
        let captured = requests.lock().unwrap();
        for critic_req in captured
            .iter()
            .filter(|r| matches!(r["model"].as_str(), Some("panel-a" | "panel-b")))
        {
            assert!(
                critic_req
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty),
                "critics must not receive host file tools without explicit allowed_roots: {critic_req}"
            );
        }
        // Privilege separation: final revision must keep untrusted <CRITIQUE_FEEDBACK> out of system prompt.
        let final_rev = captured.last().unwrap();
        assert_eq!(final_rev["model"], "final");
        assert!(
            !final_rev["system"]
                .to_string()
                .contains("CRITIQUE_FEEDBACK")
        );
        assert!(!final_rev["system"].to_string().contains("check boundary"));
    }

    // Case 2: critic_tools enabled WITH allowed_roots + allowed_models -> only authorized model inside allowed root gets host tools.
    requests.lock().unwrap().clear();
    let mut auth_profile = fusion_profile();
    auth_profile.critic_tools.enabled = true;
    auth_profile.critic_tools.allowed_roots = vec![authorized_dir.path().display().to_string()];
    auth_profile.critic_tools.allowed_models = vec!["panel-a-custom".to_owned()];
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![auth_profile];
    let gateway_url = spawn_gateway_with_config(config).await;

    // Outside allowed_roots -> rejected for all critics.
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.text().await.unwrap();
    {
        let captured = requests.lock().unwrap();
        for critic_req in captured
            .iter()
            .filter(|r| matches!(r["model"].as_str(), Some("panel-a" | "panel-b")))
        {
            assert!(
                critic_req
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty),
                "directory outside allowed_roots must never grant host file tools"
            );
        }
    }

    // Inside allowed_roots -> ONLY panel-a (in allowed_models) receives host tools; panel-b receives none.
    requests.lock().unwrap().clear();
    req["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text": format!(
            "Refactor the concurrency scheduler and distributed state machine across src/runtime/scheduler.rs to eliminate deadlock and race conditions, then verify with cargo test\n<environment_context><cwd>{}</cwd></environment_context>",
            authorized_dir.path().display()
        )}]}
    ]);
    let resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.text().await.unwrap();
    let captured = requests.lock().unwrap();
    let panel_a = captured.iter().find(|r| r["model"] == "panel-a").unwrap();
    let panel_b = captured.iter().find(|r| r["model"] == "panel-b").unwrap();
    assert!(
        panel_a
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty()),
        "authorized model inside allowed_roots must receive read-only workspace tools"
    );
    assert!(
        panel_b
            .get("tools")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty),
        "model outside critic_tools.allowed_models must not receive workspace tools"
    );
}

#[tokio::test]
async fn fusion_recovered_model_receives_half_open_probe_after_cooldown() {
    use std::sync::atomic::AtomicBool;
    let fast_healthy = Arc::new(AtomicBool::new(false));
    let healthy_flag = Arc::clone(&fast_healthy);
    let (upstream_url, requests) = spawn_scripted_fusion_upstream(move |model, _body, _idx| {
        if model == "panel-a" && !healthy_flag.load(Ordering::SeqCst) {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "upstream temporarily unavailable".to_owned(),
            );
        }
        (StatusCode::OK, custom_text_sse("ok"))
    })
    .await;

    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![fusion_profile()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    let send_routine = |session: &str| {
        let client = client.clone();
        let url = format!("{gateway_url}/v1/responses");
        let session = session.to_owned();
        async move {
            let mut req = responses_request();
            req["model"] = json!("auto/default");
            req["input"] = json!([
                {"type":"message","role":"user","content":[{"type":"input_text","text":"explain what a mutex is"}]}
            ]);
            let resp = client
                .post(url)
                .bearer_auth("gateway-key")
                .header("x-session-id", session)
                .json(&req)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            resp.text().await.unwrap()
        }
    };

    // Turn 1: `panel-a` returns 503 -> enters cooldown and reactively falls back to healthy single.
    let _ = send_routine("sess-recover-1").await;
    {
        let mut guard = requests.lock().unwrap();
        let models: Vec<&str> = guard.iter().map(|r| r["model"].as_str().unwrap()).collect();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0], "panel-a");
        assert_ne!(models[1], "panel-a");
        guard.clear();
    }

    // Turn 2 during cooldown: `panel-a` is skipped immediately without hitting upstream.
    let _ = send_routine("sess-recover-2").await;
    {
        let mut guard = requests.lock().unwrap();
        assert_eq!(guard.len(), 1);
        assert_ne!(guard[0]["model"], "panel-a");
        guard.clear();
    }

    // Upstream recovers and cooldown window elapses -> next turn sends a half-open recovery probe to `panel-a` and succeeds.
    fast_healthy.store(true, Ordering::SeqCst);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();

    let _ = send_routine("sess-recover-3").await;
    let guard = requests.lock().unwrap();
    assert_eq!(guard.len(), 1);
    assert_eq!(
        guard[0]["model"], "panel-a",
        "recovered model must receive a half-open probe after cooldown elapses"
    );
}

#[tokio::test]
async fn fusion_concurrent_failures_count_once_per_cooldown() {
    use tokio::sync::Notify;

    let attempts = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let upstream = Router::new().route(
        "/v1/messages",
        post({
            let attempts = attempts.clone();
            let entered = entered.clone();
            let release = release.clone();
            move |Json(body): Json<Value>| {
                let attempt =
                    (body["model"] == "panel-a").then(|| attempts.fetch_add(1, Ordering::SeqCst));
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    if attempt == Some(0) {
                        entered.notify_one();
                        release.notified().await;
                    }
                    let answer = match attempt {
                        Some(0..=2) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        Some(_) => "fast answer",
                        None => "backup answer",
                    };
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        custom_text_sse(answer),
                    )
                        .into_response()
                }
            }
        }),
    );
    let mut config = test_config(spawn_router(upstream).await);
    config.fusion_profiles = vec![fusion_profile()];
    let gateway = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();
    let mut request = responses_request();
    request["model"] = json!("auto/default");
    request["input"] = json!("explain what a mutex is");
    let send = |session: &str| {
        let response = client
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("x-session-id", session)
            .json(&request)
            .send();
        async move {
            let response = response.await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.text().await.unwrap();
            assert!(body.contains("response.completed"), "{body}");
            body
        }
    };
    let advance = |seconds| async move {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::time::resume();
    };

    // Both turns reached the fast model before the first 503. The late 503
    // must neither double the initial 30 s window nor restart it 10 s later.
    let late = tokio::spawn(send("held"));
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .unwrap();
    assert!(send("first-failure").await.contains("backup answer"));
    advance(10).await;
    release.notify_one();
    assert!(late.await.unwrap().contains("backup answer"));
    assert!(send("cooling").await.contains("backup answer"));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    // A failed recovery at t=31 s really does earn the next 60 s window.
    advance(21).await;
    assert!(send("probe").await.contains("backup answer"));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    advance(31).await;
    assert!(send("backoff").await.contains("backup answer"));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    advance(30).await;
    assert!(send("recovered").await.contains("fast answer"));
    assert_eq!(attempts.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn fusion_exposes_derived_vision_and_context_window_and_routes_images_to_vision_root() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    for model in &mut config.providers[0].cached_models {
        match model.id.as_str() {
            "panel-a" => {
                model.supports_image = Some(false);
                model.context_window = Some(128_000);
                model.max_output_tokens = Some(8_192);
            }
            "final" => {
                model.supports_image = Some(true);
                model.context_window = Some(200_000);
                model.max_output_tokens = Some(16_384);
            }
            "panel-b" => model.supports_image = Some(true),
            _ => {}
        }
    }
    let mut text_root = critique_fusion_profile();
    text_root.id = "text-root".to_owned();
    text_root.final_model = "panel-a-custom".to_owned();
    config.fusion_profiles = vec![fusion_profile(), text_root];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    let v1_models: Value = client
        .get(format!("{gateway_url}/v1/models"))
        .bearer_auth("gateway-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let v1_fusion = v1_models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "auto/default")
        .unwrap();
    assert_eq!(v1_fusion["supports_image"], json!(true));
    assert_eq!(v1_fusion["context_window"], json!(128_000));
    assert_eq!(v1_fusion["max_output_tokens"], json!(8_192));
    assert!(
        v1_models["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| { model["id"] == "auto/text-root" && model["supports_image"] == true }),
        "the route can use a vision-capable fallback even when the root is text-only"
    );

    let codex_catalog: Value = client
        .get(format!("{gateway_url}/v1/codex-model-catalog"))
        .bearer_auth("gateway-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let codex_fusion = codex_catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == "auto/default")
        .unwrap();
    assert_eq!(codex_fusion["context_window"], json!(128_000));
    assert_eq!(codex_fusion["input_modalities"], json!(["text", "image"]));

    let agy_models: Value = client
        .get(format!("{gateway_url}/v1/models?format=antigravity"))
        .bearer_auth("gateway-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let agy_fusion = agy_models["list"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["modelId"] == "auto/default")
        .unwrap();
    assert_eq!(agy_fusion["supportsImages"], json!(true));
    assert_eq!(agy_fusion["maxTokens"], json!(128_000));

    // A routine short prompt with an image must escalate away from text-only
    // `panel-a` (`fast_model`) directly to vision-capable `final`.
    let mut request = json!({
        "model": "auto/default",
        "stream": true,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [
                {"type": "input_text", "text": "what is in this image?"},
                {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII="}
            ]
        }]
    });
    for route in ["auto/default", "auto/text-root"] {
        request["model"] = json!(route);
        let response = client
            .post(format!("{gateway_url}/v1/responses"))
            .bearer_auth("gateway-key")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let stream = response.text().await.unwrap();
        assert!(stream.contains("event: response.completed"), "{stream}");
    }
    let captured = requests.lock().unwrap();
    assert_eq!(
        captured
            .iter()
            .map(|request| request["model"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["final", "panel-b"],
        "image turns must skip text-only fast and root models"
    );
}

#[tokio::test]
async fn fusion_anthropic_messages_reports_input_and_cached_context_usage() {
    let (upstream_url, _requests) = spawn_scripted_fusion_upstream(|_model, _body, _idx| {
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_usage\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"mock\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":880,\"cache_creation_input_tokens\":42,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":25}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        (StatusCode::OK, sse.to_owned())
    })
    .await;

    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![fusion_profile()];
    let gateway_url = spawn_gateway_with_config(config).await;
    let client = reqwest::Client::new();

    // Streaming Anthropic Messages (Claude Code path) must report input and
    // cache-read tokens on `message_delta.usage` so harnesses track context.
    let stream_resp = client
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "auto/default",
            "max_tokens": 128,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);
    let mut raw = stream_resp.text().await.unwrap().into_bytes();
    let events = drain_events(&mut raw);
    let delta_payload = events
        .iter()
        .find(|event| event.event.as_deref() == Some("message_delta"))
        .map(|event| serde_json::from_str::<Value>(&event.data).unwrap())
        .expect("message_delta event");
    assert_eq!(delta_payload["usage"]["input_tokens"], json!(120));
    assert_eq!(
        delta_payload["usage"]["cache_read_input_tokens"],
        json!(880)
    );
    assert_eq!(
        delta_payload["usage"]["cache_creation_input_tokens"],
        json!(42)
    );
    assert_eq!(delta_payload["usage"]["output_tokens"], json!(25));

    // Non-streaming Anthropic Messages preserves the exact same usage split.
    let json_resp: Value = client
        .post(format!("{gateway_url}/v1/messages"))
        .bearer_auth("gateway-key")
        .json(&json!({
            "model": "auto/default",
            "max_tokens": 128,
            "stream": false,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(json_resp["usage"]["input_tokens"], json!(120));
    assert_eq!(json_resp["usage"]["cache_read_input_tokens"], json!(880));
    assert_eq!(json_resp["usage"]["cache_creation_input_tokens"], json!(42));
    assert_eq!(json_resp["usage"]["output_tokens"], json!(25));
}

#[tokio::test]
async fn fusion_sidecar_judge_and_critics_bypass_context_engine_when_enabled() {
    let (upstream_url, requests) = spawn_scripted_fusion_upstream(|model, _body, idx| {
        if model == "judge" {
            let verdict = json!({
                "score": 2,
                "verdict": "repair",
                "issues": ["missing edge case"],
                "repair_guidance": "handle empty input"
            });
            return (StatusCode::OK, custom_text_sse(&verdict.to_string()));
        }
        if model == "panel-a" || model == "panel-b" {
            let review = json!({
                "verdict": "approve",
                "issues": [],
                "suggestions": [],
                "evidence": [],
                "summary": "approved"
            });
            return (StatusCode::OK, custom_text_sse(&review.to_string()));
        }
        let text = match (model, idx) {
            ("final", 0) => "final repaired answer",
            ("final", 1) => "unpublished critique draft",
            ("final", 2) => "approved critique answer",
            _ => "draft answer",
        };
        (
            StatusCode::OK,
            custom_text_sse(text).replace("msg_1", &format!("msg_{model}_{idx}")),
        )
    })
    .await;

    let temp_dir = tempfile::tempdir().unwrap();
    let db_path = temp_dir.path().join("context.db");
    let mut config = test_config(upstream_url);
    config.context.enabled = true;
    config.fusion_profiles = vec![fusion_profile()];
    let gateway_url = spawn_gateway_with_context(config, &db_path).await;
    let client = reqwest::Client::new();

    // Turn 1: Cascade repair turn (`panel-a` draft -> `judge` -> `final` repair).
    let mut cascade_req = responses_request();
    cascade_req["model"] = json!("auto/default");
    cascade_req["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"fix the bug in src/lib.rs and verify with cargo test"}]}
    ]);
    let cascade_resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "fusion-ctx-session")
        .json(&cascade_req)
        .send()
        .await
        .unwrap();
    assert_eq!(cascade_resp.status(), StatusCode::OK);
    let cascade_events = drain_events(&mut cascade_resp.bytes().await.unwrap().to_vec());
    let cascade_completed: Value = serde_json::from_str(
        &cascade_events
            .iter()
            .find(|event| event.event.as_deref() == Some("response.completed"))
            .unwrap()
            .data,
    )
    .unwrap();
    assert!(
        cascade_completed
            .to_string()
            .contains("final repaired answer")
    );

    // Turn 2: Critique restores the Cascade turn and synthesizes the reviews.
    let mut critique_req = responses_request();
    critique_req["model"] = json!("auto/default");
    critique_req["previous_response_id"] = cascade_completed["response"]["id"].clone();
    critique_req["input"] = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Refactor the concurrency scheduler and distributed state machine across src/runtime/scheduler.rs to eliminate deadlock and race conditions, then verify with cargo test"}]}
    ]);
    let critique_resp = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "fusion-ctx-session")
        .json(&critique_req)
        .send()
        .await
        .unwrap();
    assert_eq!(critique_resp.status(), StatusCode::OK);
    let critique_events = drain_events(&mut critique_resp.bytes().await.unwrap().to_vec());
    let critique_completed: Value = serde_json::from_str(
        &critique_events
            .iter()
            .find(|event| event.event.as_deref() == Some("response.completed"))
            .unwrap()
            .data,
    )
    .unwrap();
    // Both critics approve without findings, so the panel short-circuits and the
    // root draft is returned without a synthesis call.
    assert!(
        critique_completed
            .to_string()
            .contains("unpublished critique draft")
            && critique_completed.to_string().contains("Panel approved"),
        "{critique_completed}"
    );

    let mut follow_up = responses_request();
    follow_up["model"] = json!("auto/default");
    follow_up["previous_response_id"] = critique_completed["response"]["id"].clone();
    follow_up["input"] = json!([{
        "type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "Can you clarify the answer?"}]
    }]);
    let follow_up_stream = client
        .post(format!("{gateway_url}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "fusion-ctx-session")
        .json(&follow_up)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        follow_up_stream.contains("event: response.completed"),
        "{follow_up_stream}"
    );

    let captured = requests.lock().unwrap();
    let judge_req = captured
        .iter()
        .find(|req| req["model"] == "judge")
        .expect("judge request captured");
    assert!(
        judge_req
            .get("tools")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty),
        "judge sidecar must never receive Context Engine tools"
    );
    let critique_draft = captured[3].to_string();
    assert!(
        critique_draft.contains("fix the bug in src/lib.rs"),
        "{critique_draft}"
    );
    assert!(
        critique_draft.contains("final repaired answer"),
        "{critique_draft}"
    );
    assert!(
        !critique_draft.contains("CASCADE_REVIEW"),
        "{critique_draft}"
    );
    assert!(
        !captured
            .iter()
            .any(|req| req.to_string().contains("CRITIQUE_FEEDBACK")),
        "an approved panel must not spend a revision call"
    );
    let chained = captured[6].to_string();
    assert!(chained.contains("unpublished critique draft"), "{chained}");
    assert!(!chained.contains("approved critique answer"), "{chained}");
    assert!(!chained.contains("Fusion · Critique Review"), "{chained}");
    for idx in [1, 4, 5] {
        assert!(
            !captured[idx].to_string().contains("mixin_context_compress"),
            "judge and critic sidecars must not receive context tools"
        );
    }
    assert!(
        captured[3]["tools"]
            .to_string()
            .contains("mixin_context_compress")
    );
    for idx in [0, 2, 6] {
        assert_eq!(captured[idx]["tools"], captured[3]["tools"]);
        assert_eq!(captured[idx]["system"], captured[3]["system"]);
    }
}

// A Fusion profile with a native final model must not send a V2 control
// request to the draft, critic, or final generation route.
async fn check_fusion_v2(websocket: bool, archived: bool) {
    let (mut config, official, _, _auth) = mock_official_gateway_config(
        OfficialWebSocketBehavior::Persistent,
        Duration::from_secs(10),
    )
    .await;
    let (upstream, panel) = spawn_mock_upstream(MockMode::Text).await;
    config.providers[0].base_url = upstream;
    let mut profile = critique_fusion_profile();
    profile.final_model = "official:gpt-5.6-sol".to_owned();
    config.fusion_profiles = vec![profile];
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("context.db");
    let session = "fusion-v2-test";
    let mut input = vec![];
    if archived {
        config.context.enabled = true;
        let gateway = spawn_gateway_with_context(config.clone(), &db).await;
        let token = crate::context::request_context_checkpoint(&gateway, session).await;
        input.push(json!({"type":"compaction", "encrypted_content":token}));
    }
    input.push(json!({"type":"message", "role":"user", "content":[
        {"type":"input_text", "text":"keep the new requirement"}
    ]}));
    input.push(json!({"type":"compaction_trigger"}));
    config.context.enabled = false;
    let gateway = spawn_gateway_with_context(config, &db).await;
    let client = reqwest::Client::new();
    let url = format!("{gateway}/v1/responses");
    let mut request = json!({"model":"auto/default", "input":input, "stream":true});
    let events: Vec<Value> = if websocket {
        let mut req = url
            .replacen("http://", "ws://", 1)
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
        req.headers_mut()
            .insert("x-session-id", session.parse().unwrap());
        let (mut socket, _) = connect_async(req).await.unwrap();
        request["type"] = json!("response.create");
        socket
            .send(WsMessage::Text(request.to_string().into()))
            .await
            .unwrap();
        tokio::time::timeout(WS_RESPONSE_TIMEOUT, websocket_response_frames(&mut socket))
            .await
            .unwrap()
            .iter()
            .map(|frame| serde_json::from_str(frame).unwrap())
            .collect()
    } else {
        let response = client
            .post(&url)
            .bearer_auth("gateway-key")
            .header("x-session-id", session)
            .json(&request)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let mut bytes = response.bytes().await.unwrap().to_vec();
        drain_events(&mut bytes)
            .into_iter()
            .filter(|e| e.data != "[DONE]")
            .map(|e| serde_json::from_str(&e.data).unwrap())
            .collect()
    };
    assert!(
        official.lock().unwrap().is_empty(),
        "ordinary native generation was reached"
    );
    assert!(panel.lock().unwrap().is_empty(), "Fusion panel was reached");
    let item = assert_fusion_compaction_events(&events);
    let calls = replay_compaction_continuation(
        &client,
        &url,
        session,
        "DeepSeek-V4-Flash-custom",
        item,
        "continue",
        &panel,
    )
    .await;
    assert_eq!(calls.len(), 1);
    assert_replayed_history(&calls, "continue", archived);

    let calls = replay_compaction_continuation(
        &client,
        &url,
        session,
        "auto/default",
        item,
        "after compaction",
        &panel,
    )
    .await;
    assert!(
        !calls.is_empty(),
        "the original Fusion model was not replayed"
    );
    assert_replayed_history(&calls, "after compaction", archived);
}

async fn replay_compaction_continuation(
    client: &reqwest::Client,
    url: &str,
    session: &str,
    model: &str,
    item: &Value,
    text: &str,
    panel: &Arc<Mutex<Vec<Value>>>,
) -> Vec<Value> {
    let before = panel.lock().unwrap().len();
    let replay = client
        .post(url)
        .bearer_auth("gateway-key")
        .header("x-session-id", session)
        .json(&json!({"model":model, "stream":true, "input":[item,
          {"type":"message","role":"user","content":[{"type":"input_text","text":text}]}
        ]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut bytes = replay.bytes().await.unwrap().to_vec();
    assert!(drain_events(&mut bytes).iter().any(|event| {
        serde_json::from_str::<Value>(&event.data)
            .is_ok_and(|data| data["type"] == "response.completed")
    }));
    let calls = panel.lock().unwrap();
    calls[before..].to_vec()
}

fn assert_replayed_history(calls: &[Value], latest: &str, archived: bool) {
    assert!(calls.iter().any(|call| {
        let text = call.to_string();
        text.contains("keep the new requirement")
            && text.contains(latest)
            && (text.contains("distinctive opening request") == archived)
    }));
    assert!(
        !serde_json::to_string(calls)
            .unwrap()
            .contains("codex-mixin:context:")
    );
}

fn assert_fusion_compaction_events(events: &[Value]) -> &Value {
    let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "response.created",
            "response.output_item.done",
            "response.completed"
        ]
    );
    let response = &events[2]["response"];
    assert_eq!(response["model"], "auto/default");
    assert_eq!(response["status"], "completed");
    assert_eq!(response["output"].as_array().unwrap().len(), 1);
    let item = &response["output"][0];
    assert_eq!(item, &events[1]["item"]);
    assert_eq!(item["type"], "compaction");
    item
}

#[tokio::test]
async fn fusion_v2_http() {
    check_fusion_v2(false, false).await;
}

#[tokio::test]
async fn fusion_v2_ws() {
    check_fusion_v2(true, false).await;
}

#[tokio::test]
async fn fusion_v2_http_archive() {
    check_fusion_v2(false, true).await;
}

#[tokio::test]
async fn fusion_v2_ws_archive() {
    check_fusion_v2(true, true).await;
}

#[tokio::test]
async fn fusion_v2_rejects_unusable_history() {
    let (upstream, panel) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.fusion_profiles = vec![fusion_profile()];
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("context.db");
    config.context.enabled = true;
    let gateway = spawn_gateway_with_context(config.clone(), &db).await;
    let token = crate::context::request_context_checkpoint(&gateway, "owner").await;
    config.context.enabled = false;
    let gateway = spawn_gateway_with_context(config, &db).await;
    for (session, token) in [
        ("stranger", token.as_str()),
        ("owner", "codex-mixin:context:v2:corrupt"),
        ("owner", "opaque-provider-token"),
    ] {
        let response = reqwest::Client::new()
            .post(format!("{gateway}/v1/responses"))
            .bearer_auth("gateway-key")
            .header("x-session-id", session)
            .json(&json!({"model":"auto/default", "input":[
                {"type":"compaction","encrypted_content":token},
                {"type":"compaction_trigger"}
            ]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .json(&json!({"model":"auto/default", "input":[
            {"type":"compaction","encrypted_content":token},
            {"type":"compaction_trigger"}
        ]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(panel.lock().unwrap().is_empty());
}

#[tokio::test]
async fn fusion_v2_rejects_unusable_history_without_mutating_archive() {
    let (upstream, panel) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream);
    config.fusion_profiles = vec![fusion_profile()];
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("context.db");
    config.context.enabled = true;
    let gateway = spawn_gateway_with_context(config.clone(), &db).await;
    let token = crate::context::request_context_checkpoint(&gateway, "owner").await;
    let before = archived_items(&db);
    config.context.enabled = false;
    let gateway = spawn_gateway_with_context(config, &db).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("x-session-id", "owner")
        .json(&json!({"model":"auto/default", "input":[
            {"type":"compaction","encrypted_content":token},
            {"type":"message","role":"user","content":[
                {"type":"input_text","text":"must not be archived on failure"}
            ]},
            {"type":"compaction","encrypted_content":"opaque-provider-token"},
            {"type":"compaction_trigger"}
        ]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(archived_items(&db), before);
    assert!(panel.lock().unwrap().is_empty());
}

fn archived_items(path: &std::path::Path) -> Vec<Value> {
    let db = rusqlite::Connection::open(path).unwrap();
    db.prepare(
        "SELECT m.item_json FROM history h JOIN messages m
         ON m.session_key = h.session_key AND m.reference = h.reference
         ORDER BY h.session_key, h.position",
    )
    .unwrap()
    .query_map([], |row| row.get::<_, String>(0))
    .unwrap()
    .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
    .collect()
}
