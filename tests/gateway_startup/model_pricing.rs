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
            "launch":release,
            "legacy":release,
            "regular":{"canonical_model_id":"forge/listed","cost":{"input":2,"output":9}},
            "listed":{"cost":{"input":0,"output":0}},
            "promo":{"canonical_model_id":"forge/promo-target","cost":{"input":0,"output":0}},
            "basic":{"canonical_model_id":"forge/shared","cost":{"input":1,"output":2}},
            "first":{"canonical_model_id":"forge/ambiguous","cost":{"input":2,"output":9,"cache_write":6}},
            "second":{"canonical_model_id":"forge/ambiguous","cost":{"input":2,"output":9,"cache_write":8}}
        }},
        "relay":{"models":{
            "fast":{"canonical_model_id":"forge/series-3.1-lite","cost":{"input":8,"output":16}},
            "deal":{"canonical_model_id":"forge/relay-only","cost":{"input":1,"output":3}},
            "premium":{"canonical_model_id":"relay/shared","cost":{"input":5,"output":8}}
        }}
    })
}

async fn messages(Json(request): Json<Value>) -> impl axum::response::IntoResponse {
    let events = [
        json!({"type":"message_start","message":{
            "id":"msg_fixture","type":"message","role":"assistant","model":request["model"],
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
        ("promo-target", None),
        // The two makers use the same bare name. Each qualified estimate
        // still uses that maker's input rate for its unlisted cache rates.
        ("shared", None),
        ("forge/shared", Some(130)),
        ("relay/shared", Some(640)),
        ("ambiguous", None),
        ("relay-only", None),
    ];
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let metadata = root.join("metadata.json");
    std::fs::write(&metadata, serde_json::to_vec(&catalog()).unwrap()).unwrap();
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
