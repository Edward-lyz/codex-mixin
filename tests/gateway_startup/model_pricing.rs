use std::process::Stdio;

use axum::{Json, Router, http::header, routing::post};
use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::{ProviderModel, ProviderModelSource, ProviderPreset, ProviderProtocol};
use serde_json::{Value, json};

use super::{STARTUP_TIMEOUT, common, wait_for_runtime};

// A synthetic models.dev catalog. The maker sells the same release under
// two names, while a relay publishes its own price for a different variant.
fn catalog() -> Value {
    let release = json!({
        "canonical_model_id":"forge/series-3.1-lite",
        "cost":{
            "input":2,"output":9,"cache_read":0,"cache_write":6,
            "tiers":[{"tier":{"type":"context","size":100},"input":4}]
        }
    });
    json!({
        "forge":{"models":{
            "edition":release,
            "legacy":release,
            "regular":{"canonical_model_id":"forge/listed","cost":{"input":2,"output":9}},
            "listed":{"cost":{"input":0,"output":0}},
            "own":{"canonical_model_id":"forge/own","cost":{"input":0,"output":0}},
            "promo":{"canonical_model_id":"forge/promo-target","cost":{"input":0,"output":0}},
            "launch":{"canonical_model_id":"forge/shared","cost":{"input":1,"output":2}},
            "partial":{"canonical_model_id":"forge/shared","cost":{"input":1}},
            "preview":{"canonical_model_id":"forge/unquoted"},
            "basic":{"canonical_model_id":"forge/contested","cost":{"input":1,"output":2}},
            "read":{"canonical_model_id":"forge/read-only","cost":{"input":0,"output":0,"cache_read":0.25}},
            "write":{"canonical_model_id":"forge/write-only","cost":{"input":0,"output":0,"cache_write":6}},
            "long":{"canonical_model_id":"forge/long-only","cost":{
                "input":0,"output":0,"tiers":[{"tier":{"type":"context","size":100},"output":9}]
            }},
            "alternate":{"canonical_model_id":"forge/exact","cost":{"input":2,"output":9}},
            "first":{"canonical_model_id":"forge/ambiguous","cost":{"input":2,"output":9,"cache_write":6}},
            "second":{"canonical_model_id":"forge/ambiguous","cost":{"input":2,"output":9,"cache_write":8}}
        }},
        "relay":{"models":{
            "fast":{"canonical_model_id":"forge/series-3.1-lite","cost":{"input":8,"output":16}},
            "deal":{"canonical_model_id":"forge/relay-only","cost":{"input":1,"output":3}},
            "shared":{"canonical_model_id":"relay/shared","cost":{"input":5,"output":8}},
            "unquoted":{"canonical_model_id":"relay/unquoted","cost":{"input":5,"output":8}},
            "own":{"canonical_model_id":"relay/own","cost":{"input":5,"output":8}},
            "ambiguous":{"canonical_model_id":"relay/ambiguous","cost":{"input":5,"output":8}},
            "forge/exact":{"cost":{"input":0,"output":0}},
            "premium":{"canonical_model_id":"relay/contested","cost":{"input":5,"output":8}}
        }}
    })
}

async fn messages(Json(request): Json<Value>) -> impl axum::response::IntoResponse {
    // A different model reported on the reply must not replace a known
    // request price, including a maker's explicit zero.
    let model = match request["model"].as_str().unwrap() {
        "forge/shared" | "forge/listed" => "relay/shared",
        "unknown-route" => "forge/unquoted",
        requested => requested,
    };
    let events = [
        json!({"type":"message_start","message":{
            "id":"msg_fixture","type":"message","role":"assistant","model":model,
            "content":[],"stop_reason":null,
            "usage":{"input_tokens":50,"cache_read_input_tokens":60,"cache_creation_input_tokens":10}
        }}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ];
    let stream: String = events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect();
    ([(header::CONTENT_TYPE, "text/event-stream")], stream)
}

#[tokio::test]
async fn canonical_model_estimates_use_only_an_unambiguous_maker_price() {
    // 120 prompt tokens select the tier. In millionths of a dollar:
    // 50 * 4 + 60 * 0 + 10 * 6 + 5 * 9 = 305.
    let cases = [
        ("series-3.1-lite", Some(305)),
        ("forge/series-3.1-lite", Some(305)),
        ("relay/series-3.1-lite", None),
        ("series-3.1-lite-20261201", None),
        ("listed", Some(0)),
        ("forge/listed", Some(0)),
        ("forge/exact", Some(0)),
        ("forge/own", Some(0)),
        ("relay/own", Some(640)),
        ("promo-target", None),
        ("forge/read-only", Some(15)),
        ("write-only", Some(60)),
        ("forge/long-only", Some(45)),
        // Relay lists the bare id directly. Forge only lists an alias.
        ("shared", Some(640)),
        ("forge/shared", Some(130)),
        ("relay/shared", Some(640)),
        // The maker claims this id without a price. The relay price
        // belongs only to the bare listing and the relay's own namespace.
        ("forge/unquoted", None),
        ("unknown-route", None),
        ("unquoted", Some(640)),
        ("relay/unquoted", Some(640)),
        ("ambiguous", Some(640)),
        ("forge/ambiguous", None),
        // With only aliases, a shared bare id requires agreement.
        ("contested", None),
        ("forge/contested", Some(130)),
        ("relay/contested", Some(640)),
        ("relay-only", None),
    ];
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut provider = ProviderPreset::Custom.create("local", "fixture-key");
    provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route("/v1/messages", post(messages));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    provider.protocol = ProviderProtocol::AnthropicMessages;
    provider.api_path = "/v1/messages".into();
    provider.model_source = ProviderModelSource::Static;
    for (model, _) in cases {
        provider.selected_models.push(model.into());
        provider.cached_models.push(ProviderModel {
            id: model.into(),
            ..Default::default()
        });
    }
    let (_gateway, address, client) = pricing_gateway(root, provider, catalog()).await;
    for (model, _) in cases {
        let stream = client
            .post(format!("http://{address}/v1/messages"))
            .bearer_auth("fixture-gateway-key")
            .json(&json!({
                "model":format!("{model}-local"),"max_tokens":32,"stream":true,
                "messages":[{"role":"user","content":"hello"}]
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(stream.contains("message_stop"), "{model}: {stream}");
    }
    let output = common::tokio_cli(root)
        .args(["--no-tui", "usage", "--json"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let rows: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows.len(), cases.len());
    for (model, expected) in cases {
        let row = rows.iter().find(|row| row["model_id"] == model).unwrap();
        assert_eq!(row["request_count"], 1, "{model}");
        assert_eq!(row["error_count"], 0, "{model}");
        assert_eq!(row["input_tokens"], 50, "{model}");
        assert_eq!(row["output_tokens"], 5, "{model}");
        assert_eq!(row["cache_read_tokens"], 60, "{model}");
        assert_eq!(row["cache_creation_tokens"], 10, "{model}");
        assert_eq!(
            row["unpriced_request_count"],
            u64::from(expected.is_none()),
            "{model}"
        );
        if let Some(millionths) = expected {
            let usd = row["estimated_cost_usd"].as_f64().unwrap();
            assert!(
                (usd * 1_000_000.0 - f64::from(millionths)).abs() < 1e-8,
                "{model}: {usd}"
            );
        } else {
            assert_eq!(row.get("estimated_cost_usd"), Some(&Value::Null), "{model}");
        }
    }
}

async fn pricing_gateway(
    root: &std::path::Path,
    provider: codex_mixin::provider::ProviderDefinition,
    prices: Value,
) -> (common::Gateway, String, reqwest::Client) {
    let metadata = root.join("metadata.json");
    std::fs::write(&metadata, serde_json::to_vec(&prices).unwrap()).unwrap();
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            official_selected_models: Some(Vec::new()),
            gateway_api_key: Some("fixture-gateway-key".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut gateway = common::Gateway(
        common::tokio_cli(root)
            .env("CODEX_GATEWAY_MODEL_METADATA", &metadata)
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let address = wait_for_runtime(&root.join("runtime.json"), &mut gateway.0)
        .await
        .bind;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    (gateway, address, client)
}

#[tokio::test]
async fn gemini_thinking_is_priced_even_when_no_candidate_tokens_are_reported() {
    // A token limit can be reached entirely in hidden reasoning. The second
    // reply splits cumulative counts across frames and repeats the last one.
    let upstream = Router::new().fallback(post(|Json(body): Json<Value>| async move {
        let events = if body.to_string().contains("limit-only") {
            vec![json!({
                "candidates":[{"finishReason":"MAX_TOKENS"}],
                "usageMetadata":{"promptTokenCount":1,"thoughtsTokenCount":12,"totalTokenCount":13}
            })]
        } else {
            let counts = json!({"promptTokenCount":1,"thoughtsTokenCount":4});
            vec![
                json!({"candidates":[{"content":{"parts":[{"text":"hello"}]}}],
                    "usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":3}}),
                json!({"usageMetadata":counts}),
                json!({"candidates":[{"finishReason":"STOP"}],"usageMetadata":counts}),
            ]
        };
        let stream: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        ([(header::CONTENT_TYPE, "text/event-stream")], stream)
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut provider = ProviderPreset::Custom.create("local", "fixture-key");
    provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    provider.protocol = ProviderProtocol::GoogleGemini;
    provider.api_path = "/v1beta/models/{model}:streamGenerateContent".into();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["gemini-meter".into()];
    provider.cached_models = vec![ProviderModel {
        id: "gemini-meter".into(),
        ..Default::default()
    }];
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let prices = json!({"fixture":{"models":{"gemini-meter":{"cost":{"input":2,"output":9}}}}});
    let (_gateway, address, client) = pricing_gateway(root, provider, prices).await;

    for (input, terminal, output, thoughts) in [
        ("limit-only", "response.incomplete", 12, 12),
        ("split", "response.completed", 7, 4),
    ] {
        let stream = client
            .post(format!("http://{address}/v1/responses"))
            .bearer_auth("fixture-gateway-key")
            .json(&json!({"model":"gemini-meter-local","input":input,"stream":true}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        let event = stream
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .find(|event| event["type"] == terminal)
            .unwrap_or_else(|| panic!("{stream}"));
        let usage = &event["response"]["usage"];
        assert_eq!(usage["output_tokens"], output);
        assert_eq!(usage["output_tokens_details"]["reasoning_tokens"], thoughts);
        if terminal == "response.incomplete" {
            assert_eq!(
                event["response"]["incomplete_details"]["reason"],
                "max_output_tokens"
            );
        }
    }
    let usage = async |args: &[&str]| {
        let result = common::tokio_cli(root)
            .args(["--no-tui", "usage", "--json"])
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        serde_json::from_slice::<Vec<Value>>(&result.stdout).unwrap()
    };
    let turns = usage(&["--turns"]).await;
    assert_eq!(turns.len(), 2);
    for (thoughts, output, millionths) in [(12, 12, 110.0), (4, 7, 65.0)] {
        let row = turns
            .iter()
            .find(|row| row["reasoning_tokens"] == thoughts)
            .unwrap();
        assert_eq!(row["upstream_model_id"], "gemini-meter");
        assert_eq!(row["input_tokens"], 1);
        assert_eq!(row["output_tokens"], output);
        assert!((row["estimated_cost_usd"].as_f64().unwrap() * 1e6 - millionths).abs() < 1e-8);
    }
    let totals = usage(&[]).await;
    assert_eq!(totals.len(), 1);
    assert_eq!(totals[0]["request_count"], 2);
    assert_eq!(totals[0]["output_tokens"], 19);
    assert_eq!(totals[0]["unpriced_request_count"], 0);
    assert!((totals[0]["estimated_cost_usd"].as_f64().unwrap() * 1e6 - 175.0).abs() < 1e-8);
}
