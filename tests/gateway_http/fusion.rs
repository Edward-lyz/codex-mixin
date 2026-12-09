use super::*;

fn panel_policy() -> FusionPolicy {
    FusionPolicy {
        version: codex_mixin::config::FUSION_POLICY_VERSION,
        cost_weight_pct: 100,
        cascade_accept_score: 3,
        max_critics: 3,
        sticky_cache_min_tokens: 3_000,
        sticky_switch_margin: 22,
        rules: vec![FusionDecisionRule {
            id: "test.force_panel".to_owned(),
            min_complexity: None,
            max_complexity: None,
            min_verifiability: None,
            max_verifiability: None,
            min_failure_pressure: None,
            require_tools: None,
            min_context_tokens: None,
            pattern: FusionWorkflowPattern::Panel,
            root_role: FusionModelRole::Strong,
            root_effort: None,
            draft_effort: None,
            critic_effort: None,
            judge_effort: None,
        }],
    }
}

fn panel_fusion_profile() -> FusionProfile {
    let mut profile = fusion_profile();
    profile.policy = Some(panel_policy());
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
async fn fusion_adaptive_critique_short_circuits_on_approve_and_revises_on_feedback() {
    let (upstream_url, requests) = spawn_scripted_fusion_upstream(|model, body, call_idx| {
        let prompt = body.to_string();
        match model {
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

    // Case A: All critics approve -> short-circuit without calling final a second time.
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
        body.contains("Draft accepted without extra revision"),
        "{body}"
    );
    {
        let captured = requests.lock().unwrap();
        let final_calls = captured.iter().filter(|r| r["model"] == "final").count();
        assert_eq!(
            final_calls, 1,
            "unanimous approval must short-circuit revision"
        );
        assert_eq!(captured.len(), 3, "expected root draft + 2 critics");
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
    assert!(body.contains("Revised by root model"), "{body}");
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
    let mut bad_score = panel_fusion_profile();
    bad_score.policy.as_mut().unwrap().cascade_accept_score = 6;
    assert!(bad_score.validate().is_err());

    let mut bad_effort = panel_fusion_profile();
    bad_effort.policy.as_mut().unwrap().rules[0].root_effort = Some("turbo".to_owned());
    assert!(bad_effort.validate().is_err());

    let mut bad_version = panel_fusion_profile();
    bad_version.policy.as_mut().unwrap().version = 99;
    assert!(bad_version.validate().is_err());

    // Legacy config JSON without `effort`, `fast_model`, or `policy` auto-upgrades cleanly.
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
                "show_intermediate_results": true
            },
            {
                "id": "v2-auto-fast",
                "mode": "orchestration",
                "effort": "standard",
                "panel_models": ["panel-a-custom", "panel-b-custom"],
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
async fn fusion_panel_policy_runs_on_every_user_turn_then_routes_tool_continuations_to_final() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![panel_fusion_profile()];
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
    assert_eq!(detail_items.len(), 2);
    let panel_results = detail_items
        .iter()
        .find(|event| {
            event["item"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("## Fusion · Panel Results"))
        })
        .unwrap();
    let panel_results = panel_results["item"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(panel_results.contains("| # | Panel Model | Status | Result |"));
    assert!(panel_results.contains("<code>panel-a-custom</code>"));
    assert!(panel_results.contains("<code>panel-b-custom</code>"));
    assert_eq!(panel_results.matches("<details>").count(), 2);
    assert!(detail_items.iter().any(|event| {
        event["item"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("## Fusion · Judge Synthesis"))
    }));
    let completed = events
        .into_iter()
        .find(|event| event.event.as_deref() == Some("response.completed"))
        .unwrap();
    let completed: Value = serde_json::from_str(&completed.data).unwrap();
    assert_eq!(completed["response"]["model"], "auto/default");
    assert_eq!(completed["response"]["output"][0]["type"], "message");
    assert_eq!(completed["response"]["output"][1]["type"], "message");
    assert_eq!(completed["response"]["output"][2]["type"], "message");

    let first_turn_requests = requests.lock().unwrap().clone();
    assert_eq!(first_turn_requests.len(), 4);
    let mut models = first_turn_requests
        .iter()
        .map(|request| request["model"].as_str().unwrap())
        .collect::<Vec<_>>();
    models.sort_unstable();
    assert_eq!(models, ["final", "judge", "panel-a", "panel-b"]);
    let final_request = first_turn_requests
        .iter()
        .find(|request| request["model"] == "final")
        .unwrap();
    assert!(
        !final_request["system"]
            .to_string()
            .contains("JUDGE_ANALYSIS"),
        "advisory analysis must stay out of the system prompt"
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

#[tokio::test]
async fn fusion_time_rotation_routes_directly_to_the_active_model() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut config = test_config(upstream_url);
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
    config.fusion_profiles = vec![profile];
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
    assert!(!response_body.contains("Fusion · Panel Results"));

    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0]["model"], "panel-a");
}

#[tokio::test]
async fn fusion_can_hide_intermediate_results() {
    let (upstream_url, requests) = spawn_mock_upstream(MockMode::Text).await;
    let mut profile = panel_fusion_profile();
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
async fn fusion_panels_run_concurrently() {
    let (upstream_url, requests, max_active) =
        spawn_fusion_mock_upstream(Some(Arc::new(tokio::sync::Barrier::new(2))), Vec::new()).await;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![panel_fusion_profile()];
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
        .expect("Fusion panel requests must overlap")
        .unwrap();
    assert!(body.contains("response.completed"), "{body}");
    assert_eq!(max_active.load(Ordering::SeqCst), 2);
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request["model"] == "judge"),
        "both panels must succeed before the judge runs"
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
                let output = if body["instructions"]
                    .as_str()
                    .is_some_and(|instructions| {
                        instructions.contains("substantive, concise report")
                    })
                {
                    r#"{"findings":["Official panel finding."],"risks":[],"recommendations":["Official recommendation."],"evidence":["official evidence"]}"#
                } else {
                    "official result"
                };
                let item = json!({
                    "id":"msg_official",
                    "type":"message",
                    "status":"completed",
                    "role":"assistant",
                    "content":[{"type":"output_text","text":output,"annotations":[]}]
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(format!(
                        "event: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
                        json!({
                            "type":"response.output_item.done",
                            "output_index":0,
                            "item":item
                        }),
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
        panel_models: vec![
            "official:gpt-5.6-sol".to_owned(),
            "panel-a-custom".to_owned(),
        ],
        judge_model: "judge-custom".to_owned(),
        final_model: "official:gpt-5.6-sol".to_owned(),
        policy: Some(panel_policy()),
        min_successful: 2,
        max_completion_tokens: 2048,
        timeout_ms: 300_000,
        show_intermediate_results: true,
        panel_tools: PanelToolsConfig {
            enabled: false,
            ..PanelToolsConfig::default()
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
    let upstream_models = upstream_requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request["model"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert!(upstream_models.contains(&"panel-a".to_owned()));
    assert!(upstream_models.contains(&"judge".to_owned()));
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
        assert!(official[1].to_string().contains("JUDGE_ANALYSIS"));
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
    assert_eq!(upstream_requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn fusion_degrades_on_partial_and_total_panel_failure() {
    let (upstream_url, requests, _) = spawn_fusion_mock_upstream(None, vec!["panel-b"]).await;
    let mut partial_profile = panel_fusion_profile();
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
        requests
            .lock()
            .unwrap()
            .iter()
            .any(|body| body["model"] == "judge")
    );

    let (upstream_url, requests, _) =
        spawn_fusion_mock_upstream(None, vec!["panel-a", "panel-b"]).await;
    let mut config = test_config(upstream_url);
    config.fusion_profiles = vec![panel_fusion_profile()];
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
    assert!(body.contains("panel results below minimum"), "{body}");
    assert!(body.contains("response.completed"));
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 3);
    assert!(!captured.iter().any(|body| body["model"] == "judge"));
    assert!(captured.iter().any(|body| body["model"] == "final"));
}

#[tokio::test]
async fn fusion_panel_tool_loop_stops_at_round_limit() {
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
    let mut profile = panel_fusion_profile();
    profile.panel_models = vec!["panel-a-custom".to_owned()];
    profile.min_successful = 1;
    profile.panel_tools.enabled = true;
    profile.panel_tools.max_rounds = 1;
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
    let panel_requests = captured
        .iter()
        .filter(|request| request["model"] == "panel-a")
        .collect::<Vec<_>>();
    assert_eq!(panel_requests.len(), 2);
    assert!(
        panel_requests[1]
            .to_string()
            .contains("tool budget is exhausted")
    );
    assert_eq!(captured.last().unwrap()["model"], "final");
}
