mod common;

use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{Json, Router, http::StatusCode, routing::get};
use codex_mixin::{
    application::provider::{discovery::refresh_provider_models, models::probe_provider_models},
    config::{StoredGatewayConfig, save_stored_config_to_path, stored_config_path},
    provider::{ProviderModel, ProviderPreset, ProviderProtocol},
};
use serde_json::json;

const CHILD_CASE_ENV: &str = "CODEX_MIXIN_PROBE_CACHE_TEST_CASE";
const MODEL_ID: &str = "probe-cache-regression-model";
const PROVIDER_IDS: [&str; 2] = ["first", "second"];
const REFRESH_ROUNDS: usize = 3;

// Sub2API's wallet always reports a balance. Dashboard usage is optional.
// Synthetic examples follow GatewayHandler.usageUnrestricted and Magpie #881.
#[tokio::test]
async fn discover_wallet_without_spend_then_read_actual_charges_without_a_fake_limit() {
    let root = tempfile::tempdir().unwrap();
    let config_path = root.path().join("config.json");
    let metadata = root.path().join("models.json");
    std::fs::write(&metadata, "{}").unwrap();
    let stage = Arc::new(AtomicUsize::new(0));
    let current = stage.clone();
    let app = Router::new()
        .route(
            "/v1/models",
            get(|| async { Json(json!({"data": [{"id": MODEL_ID}]})) }),
        )
        .route(
            "/v1/usage",
            get(move |headers: axum::http::HeaderMap| {
                let stage = current.load(Ordering::SeqCst);
                async move {
                    assert_eq!(headers["authorization"], "Bearer local-test-key");
                    Json(match stage {
                        0 => json!({
                            "mode": "unrestricted", "isValid": true, "unit": "USD",
                            "remaining": 7.25, "balance": 7.25
                        }),
                        1 => json!({
                            "mode": "unrestricted", "isValid": true, "unit": "USD",
                            "remaining": 0.0, "balance": 0.0,
                            "usage": {"total": {"cost": 16.0, "actual_cost": 4.0}}
                        }),
                        _ => json!({
                            "mode": "quota_limited", "isValid": true, "unit": "USD",
                            "remaining": 6.0,
                            "quota": {"used": 2.0, "limit": 8.0, "remaining": 6.0}
                        }),
                    })
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut provider = ProviderPreset::Custom.create("wallet", "local-test-key");
    provider.base_url = format!("http://{address}");
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            providers: vec![provider],
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();
    let command = || {
        let mut cmd = common::tokio_cli(root.path());
        cmd.env("PATH", "")
            .env("CODEX_GATEWAY_MODEL_METADATA", &metadata)
            .arg("--no-tui");
        cmd
    };
    let output = command()
        .args(["providers", "discover", "wallet"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let saved = codex_mixin::config::load_stored_config_from_path(&config_path)
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.providers[0].quota_url,
        Some(format!("http://{address}/v1/usage"))
    );
    assert_eq!(saved.providers[0].quota_currency.as_deref(), Some("USD"));
    for (index, (used, limit, remaining)) in [
        (None, None, 7.25),
        (Some(4.0), None, 0.0),
        (Some(2.0), Some(8.0), 6.0),
    ]
    .into_iter()
    .enumerate()
    {
        stage.store(index, Ordering::SeqCst);
        let output = command()
            .args(["quota", "--provider", "wallet", "--json"])
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0]["error"].is_null(), "{rows:?}");
        assert_eq!(rows[0]["currency"], "USD");
        assert_eq!(rows[0]["used"], json!(used));
        assert_eq!(rows[0]["value"], json!(used));
        assert_eq!(rows[0]["limit"], json!(limit));
        assert_eq!(rows[0]["remaining"], remaining);
    }
    server.abort();
}

#[test]
fn refresh_reuses_probe_results() {
    if let Ok(case) = std::env::var(CHILD_CASE_ENV) {
        // A separate process isolates configuration without mutating global env in tests.
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(check_repeated_refresh(&case));
        return;
    }

    for case in ["supported", "indeterminate"] {
        let directory = tempfile::tempdir().unwrap();
        let metadata_path = directory.path().join("metadata.json");
        // A relay publishes the same outlier under multiple aliases. Its
        // preferred catalog rank must not override independent providers.
        std::fs::write(
            &metadata_path,
            serde_json::to_vec(&json!({
                "openrouter":{"models":{
                    (MODEL_ID):{"limit":{"context":1000000,"output":524288}},
                    "vendor/probe-cache-regression-model":{"limit":{"context":1000000,"output":524288}},
                    "another/probe-cache-regression-model":{"limit":{"context":1000000,"output":524288}}
                }},
                "first-source":{"models":{
                    (MODEL_ID):{"limit":{"context":1000000,"output":262144}},
                    "probe-cache-regression-model-fast":{"limit":{"context":1000000,"output":524288}}
                }},
                "second-source":{"models":{
                    "vendor/Probe-Cache-Regression-Model":{"limit":{"context":1000000,"output":if case == "supported" {262144} else {0}}}
                }},
                "conflicting-source":{"models":{
                    (MODEL_ID):{"limit":{"context":1000000,"output":524288}},
                    "vendor/probe-cache-regression-model":{"limit":{"context":1000000,"output":128000}}
                }}
            }))
            .unwrap(),
        )
        .unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "refresh_reuses_probe_results", "--nocapture"])
            .env(CHILD_CASE_ENV, case)
            .env("CODEX_GATEWAY_CONFIG", directory.path().join("config.json"))
            .env("CODEX_GATEWAY_MODEL_METADATA", metadata_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{case}:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

async fn check_repeated_refresh(case: &str) {
    let successful_baseline = match case {
        "supported" => true,
        "indeterminate" => false,
        _ => panic!("unknown test case: {case}"),
    };
    let completions = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&completions);
    let app = Router::new()
        .route(
            "/v1/models",
            get(|| async { Json(json!({"data": [{"id": MODEL_ID}]})) }),
        )
        .route(
            "/v1/chat/completions",
            axum::routing::post(move |Json(body): Json<serde_json::Value>| {
                let counted = Arc::clone(&counted);
                async move {
                    assert_eq!(body["model"], MODEL_ID);
                    counted.fetch_add(1, Ordering::SeqCst);
                    if !successful_baseline {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            [("content-type", "application/json")],
                            "{\"error\":{\"message\":\"rate limited\"}}",
                        );
                    }
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\ndata: [DONE]\n\n",
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let providers = PROVIDER_IDS
        .map(|id| {
            let mut provider = ProviderPreset::Custom.create(id, "local-test-key");
            provider.base_url = format!("http://{address}");
            provider.protocol = ProviderProtocol::OpenAiChat;
            provider.api_path = "/v1/chat/completions".to_owned();
            // Keep quota discovery out of this test's inference count.
            provider.quota_url = Some(format!("http://{address}/quota"));
            provider.cached_models = vec![ProviderModel {
                id: MODEL_ID.to_owned(),
                ..ProviderModel::default()
            }];
            provider.selected_models = vec![MODEL_ID.to_owned()];
            provider.models_refreshed_at_ms = Some(1);
            provider
        })
        .to_vec();
    let config_path = stored_config_path();
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            providers,
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();

    let mut cumulative_requests = Vec::new();
    for _ in 0..REFRESH_ROUNDS {
        for id in PROVIDER_IDS {
            refresh_provider_models(id).await.unwrap();
            probe_provider_models(id, None, true, false).await.unwrap();
        }
        cumulative_requests.push(completions.load(Ordering::SeqCst));
    }
    let expected_requests = PROVIDER_IDS.len() * if successful_baseline { 6 } else { 1 };
    let stored = codex_mixin::config::load_stored_config_from_path(&config_path)
        .unwrap()
        .unwrap();
    for id in PROVIDER_IDS {
        let provider = stored.providers.iter().find(|p| p.id == id).unwrap();
        let model = provider
            .cached_models
            .iter()
            .find(|m| m.id == MODEL_ID)
            .unwrap();
        assert_eq!(model.max_output_tokens, Some(262_144));
        assert_eq!(model.context_window, Some(1_000_000));
    }
    assert_eq!(
        cumulative_requests,
        vec![expected_requests; REFRESH_ROUNDS],
        "unchanged providers must not repeat inference probes after the first refresh"
    );
    // An explicit probe must bypass even an indeterminate cached attempt.
    for id in PROVIDER_IDS {
        let output = common::cli(config_path.parent().unwrap())
            .args(["--no-tui", "provider", "probe", id])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let expected = if successful_baseline {
            "1 models checked, 1 reachable, 0 indeterminate"
        } else {
            "1 models checked, 0 reachable, 1 indeterminate"
        };
        assert!(stdout.contains(expected), "{stdout}");
    }
    assert_eq!(completions.load(Ordering::SeqCst), expected_requests * 2);
    server.abort();
    let cache: serde_json::Value = serde_json::from_slice(
        &std::fs::read(config_path.with_file_name("provider-capabilities.json")).unwrap(),
    )
    .unwrap();
    for id in PROVIDER_IDS {
        assert!(cache["providers"][id]["models"][MODEL_ID].is_object());
    }
}

// New API refusals can be HTTP 200 as well as 401 (yetone/magpie c9e47f04).
// A relay may also echo request data or include default counters on failure.
#[tokio::test]
async fn refused_quota_replies_never_supply_balances_or_echo_response_bodies() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.json");
    let metadata = root.path().join("models.json");
    std::fs::write(&metadata, "{}").unwrap();
    let app = Router::new()
        .route(
            "/v1/models",
            get(|| async { Json(json!({"data": [{"id": MODEL_ID}]})) }),
        )
        .route(
            "/api/usage/token/",
            get(|| async {
                Json(json!({
                    "success": false, "message": "New-Api-User missing synthetic-echo",
                    "data": {"used": 0, "limit": 0}
                }))
            }),
        )
        .route(
            "/api/user/self",
            get(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "success": false, "message": "New-Api-User mismatch synthetic-echo"
                    })),
                )
            }),
        )
        .route(
            "/proxy",
            get(|| async { (StatusCode::BAD_GATEWAY, "synthetic-echo") }),
        )
        .route(
            "/v1/usage",
            get(|| async {
                Json(json!({"success": true, "used": 2, "limit": 10, "currency": "USD"}))
            }),
        )
        .route(
            "/v1/dashboard/billing/usage",
            get(|| async { Json(json!({"total_usage": 375})) }),
        )
        .route(
            "/v1/dashboard/billing/subscription",
            get(|| async { Json(json!({"success": false, "hard_limit_usd": 99, "limit": 99})) }),
        )
        .route(
            "/api/status",
            get(|| async {
                Json(json!({"success": false, "data": {
                    "display_in_currency": true, "quota_per_unit": 1000, "quota_display_type": "USD"
                }}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let interrupted = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = interrupted.local_addr().unwrap();
    let close = tokio::spawn(async move {
        let _ = interrupted.accept().await;
    });
    let mut providers: Vec<_> = [
        ("discoverable", None),
        ("refused", Some("/api/usage/token/")),
        ("unauthorized", Some("/api/user/self")),
        ("proxy", Some("/proxy")),
        ("billing", Some("/v1/dashboard/billing/usage")),
    ]
    .into_iter()
    .map(|(id, path)| {
        let mut provider = ProviderPreset::Custom.create(id, "local-test-key");
        provider.base_url = base.clone();
        provider.quota_url = path.map(|path| format!("{base}{path}"));
        provider
    })
    .collect();
    let mut disconnected = ProviderPreset::Custom.create("interrupted", "local-test-key");
    disconnected.base_url = format!("http://{address}");
    disconnected.quota_url = Some(format!("http://{address}/quota?username=synthetic-echo"));
    providers.push(disconnected);
    save_stored_config_to_path(
        &config,
        &StoredGatewayConfig {
            providers,
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();
    let command = || {
        let mut cmd = common::tokio_cli(root.path());
        cmd.env("PATH", "")
            .env("CODEX_GATEWAY_MODEL_METADATA", &metadata)
            .arg("--no-tui");
        cmd
    };
    let discovered = command()
        .args(["providers", "discover", "discoverable"])
        .output()
        .await
        .unwrap();
    assert!(
        discovered.status.success(),
        "{}",
        String::from_utf8_lossy(&discovered.stderr)
    );
    let saved = codex_mixin::config::load_stored_config_from_path(&config)
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.providers[0].quota_url,
        Some(format!("{base}/v1/usage"))
    );
    let output = command().args(["quota", "--json"]).output().await.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for bytes in [
        &output.stdout,
        &output.stderr,
        &discovered.stdout,
        &discovered.stderr,
    ] {
        assert!(!String::from_utf8_lossy(bytes).contains("synthetic-echo"));
    }
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let row = |id: &str| rows.iter().find(|row| row["provider_id"] == id).unwrap();
    assert_eq!(row("discoverable")["remaining"], 8.0);
    for (id, hint) in [
        ("refused", "New-Api-User"),
        ("unauthorized", "401"),
        ("proxy", "502"),
    ] {
        let failed = row(id);
        assert!(failed["error"].as_str().unwrap().contains(hint), "{failed}");
        assert!(failed["value"].is_null() && failed["remaining"].is_null());
        assert!(failed["raw"].is_null());
    }
    assert!(
        row("unauthorized")["error"]
            .as_str()
            .unwrap()
            .contains("New-Api-User")
    );
    let billing = row("billing");
    assert_eq!(billing["used"], 3.75);
    assert!(billing["limit"].is_null() && billing["currency"].is_null());
    assert!(row("interrupted")["error"].is_string());
    close.abort();
    server.abort();
}
