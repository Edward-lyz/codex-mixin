mod common;
#[path = "../desktop/src/quota_window.rs"]
mod desktop_quota_window;

use axum::{Json, Router, routing::get};
use codex_mixin::{config::StoredGatewayConfig, provider::ProviderPreset};
use serde_json::{Value, json};

async fn go_quota_output(status: axum::http::StatusCode, response: Value, args: &[&str]) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/zen/go", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/zen/go/v1/usage",
        get(move |headers: axum::http::HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer go-fixture");
            assert!(!headers["x-opencode-session"].is_empty());
            assert!(!headers.contains_key("cookie"));
            (status, Json(response))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut provider = ProviderPreset::OpenCodeGo.create("my-plan", "go-fixture");
    provider.base_url = base;
    let output = read_quota(provider, args).await;
    server.abort();
    output
}

async fn read_quota(provider: codex_mixin::provider::ProviderDefinition, args: &[&str]) -> String {
    let root = tempfile::tempdir().unwrap();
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
        .args(["--no-tui", "quota", "--provider", "my-plan"])
        .args(args)
        .env("PATH", "")
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("go-fixture"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("go-fixture"));
    text
}

#[tokio::test]
async fn go_key_rejects_a_quota_override_on_another_origin() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut provider = ProviderPreset::OpenCodeGo.create("my-plan", "go-fixture");
    provider.base_url = format!("http://localhost:{}/zen/go", address.port());
    provider.quota_url = Some(format!("http://{address}/v1/usage?marker=go-fixture"));
    let output = read_quota(provider, &["--json"]).await;
    let rows: Vec<Value> = serde_json::from_str(&output).unwrap();
    assert!(rows[0]["error"].as_str().unwrap().contains("same origin"));
}

#[tokio::test]
async fn go_key_reports_fixed_resets_before_first_use_without_a_dashboard_login() {
    // Synthetic OpenCode Go /v1/usage like yetone/magpie#11464. Only the
    // unused rolling window has a moving placeholder for its reset.
    let usage = json!({"usage": {
        "rolling": {"status":"ok","percent":0,"resetsAt":"2099-01-02T05:00:00.000Z"},
        "weekly": {"status":"ok","percent":0,"resetsAt":"2099-01-05T00:00:00.000Z"},
        "monthly": {"status":"ok","percent":0,"resetsAt":"2099-01-20T03:08:37.000Z"}
    }});
    let output = go_quota_output(axum::http::StatusCode::OK, usage.clone(), &["--json"]).await;
    let rows: Vec<Value> = serde_json::from_str(&output).unwrap();
    assert_eq!(rows.len(), 3, "{rows:?}");
    for row in &rows {
        assert_eq!(row["provider_id"], "my-plan");
        assert_eq!(row["used"], 0.0);
        assert_eq!(row["remaining"], 100.0);
        assert_eq!(row["unit"], "percent");
        assert_eq!(row["currency"], Value::Null);
    }
    assert_eq!(rows[0]["quota_id"], "five_hour");
    assert_eq!(rows[0]["reset_at"], Value::Null);
    assert_eq!(rows[0]["window_seconds"], 18_000);
    assert_eq!(rows[1]["quota_id"], "weekly");
    assert_eq!(rows[1]["window_seconds"], 604_800);
    assert_eq!(rows[1]["reset_at"], "2099-01-05T00:00:00.000Z");
    assert_eq!(rows[2]["quota_id"], "monthly");
    assert_eq!(rows[2]["window_seconds"], Value::Null);
    assert_eq!(rows[2]["reset_at"], "2099-01-20T03:08:37.000Z");
    // A reset countdown needs only the timestamp. The desktop pace marker
    // must not infer a 30-day month from the CLI's label or quota ID.
    let duration = |row: &Value| {
        desktop_quota_window::infer_seconds(
            row["window_seconds"].as_u64(),
            row["quota_id"].as_str(),
            row["label"].as_str().unwrap(),
        )
    };
    assert_eq!(duration(&rows[0]), Some(18_000));
    assert_eq!(duration(&rows[1]), Some(604_800));
    assert_eq!(duration(&rows[2]), None);
    let plain = go_quota_output(axum::http::StatusCode::OK, usage, &[]).await;
    assert!(plain.contains("remaining 100.0%"), "{plain}");
    assert!(plain.contains("2099-01-05T00:00:00.000Z"), "{plain}");
    assert!(!plain.contains("2099-01-02T05:00:00.000Z"));
}

#[tokio::test]
async fn go_key_keeps_exhausted_windows_distinct_from_missing_readings_and_refusals() {
    use axum::http::StatusCode;
    let usage = json!({"usage": {
        "rolling": {"status":"ok","percent":37,"resetsAt":"2099-01-02T05:00:00Z"},
        "weekly": {"status":"rate-limited","percent":100,"resetsAt":"invalid"},
        "monthly": {"status":"ok","percent":null}
    }});
    let output = go_quota_output(StatusCode::OK, usage, &["--json"]).await;
    let rows: Vec<Value> = serde_json::from_str(&output).unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["remaining"], 63.0);
    assert_eq!(rows[0]["reset_at"], "2099-01-02T05:00:00Z");
    assert_eq!(rows[1]["remaining"], 0.0);
    assert_eq!(rows[1]["reset_at"], Value::Null);

    let refused = json!({
        "success": false, "message":"go-fixture", "usage":{"weekly":{"status":"ok", "percent":0}}
    });
    for (status, reply, expected) in [
        (StatusCode::UNAUTHORIZED, refused.clone(), "401"),
        (StatusCode::FORBIDDEN, refused.clone(), "subscription"),
        (StatusCode::OK, refused, "failure"),
        (
            StatusCode::OK,
            json!({"usage":{"weekly":{"status":"ok","percent":null}}}),
            "no valid",
        ),
    ] {
        let output = go_quota_output(status, reply, &["--json"]).await;
        let rows: Vec<Value> = serde_json::from_str(&output).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0]["error"].as_str().unwrap().contains(expected),
            "{rows:?}"
        );
        assert_eq!(rows[0]["value"], Value::Null);
        assert_eq!(rows[0]["remaining"], Value::Null);
    }
}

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

#[tokio::test]
async fn oneapi_monthly_rows_keep_only_the_reported_quota_boundary() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/dated",
            get(|| async {
                Json(json!({"data":{"used_quota":80,"month_quota_limit":100,
            "reset_at":"2099-02-01T00:00:00+08:00","window_seconds":2678400}}))
            }),
        )
        .route(
            "/undated",
            get(|| async {
                Json(json!({"data":{"used_quota":80,"month_quota_limit":100,
            "expires_at":4070908800_i64}}))
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (path, reset) in [
        ("dated", Some("2099-02-01T00:00:00+08:00")),
        ("undated", None),
    ] {
        let mut provider = ProviderPreset::Custom.create("my-plan", "local-fixture");
        provider.base_url = base.clone();
        provider.quota_url = Some(format!("{base}/{path}"));
        provider.quota_username = Some("fixture".into());
        provider.quota_parser = codex_mixin::provider::ProviderQuotaParser::BaiduOneApi;
        let rows: Vec<Value> =
            serde_json::from_str(&read_quota(provider, &["--json"]).await).unwrap();
        assert_eq!(rows[0]["used"].as_f64(), Some(80.0));
        assert_eq!(rows[0]["reset_at"].as_str(), reset);
        assert_eq!(rows[0]["window_seconds"].as_u64(), reset.map(|_| 2678400));
    }
    server.abort();
}
