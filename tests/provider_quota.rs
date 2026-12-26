mod common;

use axum::{Json, Router, routing::get};
use codex_mixin::{config::StoredGatewayConfig, provider::ProviderPreset};
use serde_json::{Value, json};

fn usd_status(display_in_currency: bool) -> Value {
    json!({
        "display_in_currency": display_in_currency,
        "quota_per_unit": 1000, "quota_display_type": "USD"
    })
}

async fn new_api_output(data: Value, status: Value, args: &[&str]) -> Vec<u8> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/tenant", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/tenant/api/usage/token/",
            get(move || async move { Json(json!({"code": true, "data": data})) }),
        )
        .route(
            "/tenant/api/status",
            get(move || async move { Json(json!({"data": status})) }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let mut provider = ProviderPreset::Custom.create("relay", "fixture-key");
    provider.quota_url = Some(format!("{base}/api/usage/token/"));
    provider.quota_currency = Some("CNY".to_owned());
    provider.base_url = base;
    let config = StoredGatewayConfig {
        providers: vec![provider],
        ..Default::default()
    };
    std::fs::write(
        root.path().join("config.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
    let output = common::tokio_cli(root.path())
        .args(["--no-tui", "quota", "--provider", "relay"])
        .args(args)
        .env("PATH", "")
        .output()
        .await
        .unwrap();
    server.abort();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

async fn new_api_quota(data: Value, status: Value) -> Value {
    let output = new_api_output(data, status, &["--json"]).await;
    let mut rows: Vec<Value> = serde_json::from_slice(&output).unwrap();
    assert_eq!(rows.len(), 1);
    rows.pop().unwrap()
}

#[tokio::test]
async fn unlimited_key_reports_wallet_and_plan_at_the_live_rate() {
    // Relay response shape reported in yetone/magpie#9603, with synthetic amounts.
    let data = json!({
        "object": "token_usage", "unlimited_quota": true,
        "total_available": -1000, "total_used": 2000,
        "user_quota": {
            "total_used": 5000, "total_available": 10000, "subscription_available": "2500"
        }
    });
    let row = new_api_quota(data.clone(), usd_status(true)).await;
    assert_eq!(row["error"], Value::Null);
    assert_eq!(row["remaining"], 12.5);
    assert_eq!(row["used"], 5.0);
    assert_eq!(row["limit"], Value::Null);
    assert_eq!(row["currency"], "USD");
    assert_eq!(row["raw"]["data"]["user_quota"]["total_available"], 10000);
    let text = String::from_utf8(new_api_output(data, usd_status(true), &[]).await).unwrap();
    assert!(text.contains("remaining 12.5 USD"), "{text}");
}

#[tokio::test]
async fn plan_balance_does_not_require_or_invent_account_spend() {
    let row = new_api_quota(
        json!({
            "object": "token_usage", "unlimited_quota": true,
            "total_used": 42000, "total_available": 0,
            "user_quota": {"total_available": 0, "subscription_available": 7500}
        }),
        usd_status(true),
    )
    .await;
    assert_eq!(row["error"], Value::Null);
    assert_eq!(row["remaining"], 7.5);
    assert_eq!(row["used"], Value::Null);
    assert_eq!(row["value"], Value::Null);
    assert_eq!(row["limit"], Value::Null);

    let raw = new_api_quota(
        json!({
            "object": "token_usage", "unlimited_quota": true,
            "user_quota": {"subscription_available": 9000}
        }),
        usd_status(false),
    )
    .await;
    assert_eq!(raw["error"], Value::Null);
    assert_eq!(raw["remaining"], 9000.0);
    assert_eq!(raw["currency"], Value::Null);
}

#[tokio::test]
async fn exhausted_capped_key_keeps_its_own_zero_balance() {
    let row = new_api_quota(
        json!({
            "object": "token_usage", "unlimited_quota": false,
            "total_used": 3000, "total_granted": 3000, "total_available": 0,
            "user_quota": {"total_available": 10000, "subscription_available": 7500}
        }),
        usd_status(true),
    )
    .await;
    assert_eq!(row["error"], Value::Null);
    assert_eq!(row["remaining"], 0.0);
    assert_eq!(row["used"], 3.0);
    assert_eq!(row["limit"], 3.0);
}

#[tokio::test]
async fn unlimited_key_without_account_quota_has_no_measured_balance() {
    for account in [
        None,
        Some(json!({})),
        Some(json!({
            "total_used": null, "total_granted": null,
            "total_available": null, "subscription_available": null
        })),
    ] {
        let mut data = json!({
            "object": "token_usage", "unlimited_quota": true,
            "total_used": 3000, "total_granted": 3000, "total_available": 0
        });
        if let Some(account) = account {
            data["user_quota"] = account;
        }
        let row = new_api_quota(data, usd_status(true)).await;
        assert_eq!(row["error"], Value::Null);
        assert_eq!(row["used"], 3.0);
        assert_eq!(row["limit"], Value::Null);
        assert_eq!(row["remaining"], Value::Null);
    }
}

#[tokio::test]
async fn cny_counters_require_the_sites_exchange_rate() {
    let data = json!({
        "object": "token_usage", "unlimited_quota": true,
        "user_quota": {
            "total_used": 500, "total_available": 1000, "subscription_available": 1000
        }
    });
    let mut status = json!({
        "display_in_currency": true, "quota_display_type": "CNY", "quota_per_unit": 1000
    });
    for invalid in [None, Some(json!(0)), Some(json!("NaN"))] {
        if let Some(rate) = invalid {
            status["usd_exchange_rate"] = rate;
        }
        let raw = new_api_quota(data.clone(), status.clone()).await;
        assert_eq!(raw["error"], Value::Null);
        assert_eq!(raw["currency"], Value::Null);
        assert_eq!(raw["remaining"], 2000.0);
        assert_eq!(raw["used"], 500.0);
    }
    status["usd_exchange_rate"] = json!(7);
    let row = new_api_quota(data, status).await;
    assert_eq!(row["error"], Value::Null);
    assert_eq!(row["currency"], "CNY");
    assert_eq!(row["remaining"], 14.0);
    assert_eq!(row["used"], 3.5);
    assert_eq!(row["limit"], Value::Null);
}
