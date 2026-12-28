use super::*;
use axum::{Json, body::Body, routing::get};
use std::convert::Infallible;

/// Drive the real issuer, middleware, relay and ledger. The first provider
/// advertises a measurable request quota. The second only has a percentage.
#[tokio::test]
async fn grants_enforce_model_concurrency_and_provider_shares() {
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let release = Arc::new(Notify::new());
    let upstream = Router::new()
        .route("/v1/responses", post(|State(gate): State<Arc<Notify>>, Json(body): Json<Value>| async move {
            let model = body["model"].as_str().unwrap().to_owned();
            if model == "failed" {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            if model != "slow" {
                return quota_warmup_http_response(&model);
            }
            let frames = async_stream::stream! {
                yield Ok::<_, Infallible>("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ready\"}\n\n".to_owned());
                gate.notified().await;
                yield Ok(quota_warmup_sse(&model));
            };
            Response::builder().header(header::CONTENT_TYPE, "text/event-stream").body(Body::from_stream(frames)).unwrap()
        }))
        .route("/requests", get(|| async {
            Json(json!({"unit":"requests","limit":10,"used":3,
                "reset_at":(chrono::Utc::now()+chrono::Duration::hours(1)).to_rfc3339()}))
        }))
        .route("/percent", get(|| async {
            Json(json!({"unit":"percent","limit":100,"used":70,
                "reset_at":(chrono::Utc::now()+chrono::Duration::hours(1)).to_rfc3339()}))
        }))
        .with_state(release.clone());
    let vendor = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let provider = |id: &str, models: &[&str], quota: &str| {
        let mut provider = ProviderPreset::Custom.create(id, "fixture-only");
        provider.base_url = url.clone();
        provider.quota_url = Some(format!("{url}/{quota}"));
        provider.model_source = ProviderModelSource::Static;
        provider.model_selection = ModelSelectionMode::All;
        provider.cached_models = models
            .iter()
            .map(|id| ProviderModel {
                id: (*id).into(),
                ..Default::default()
            })
            .collect();
        provider
    };
    let config = root.path().join("config.json");
    let mut host = StoredGatewayConfig {
        providers: vec![
            provider("shared", &["slow", "fast", "failed"], "requests"),
            provider("other", &["fast"], "percent"),
        ],
        failover_routes: vec![
            codex_mixin::config::FailoverRoute {
                id: None,
                source: "failed-shared".into(),
                fallbacks: vec!["fast-other".into()],
            },
            codex_mixin::config::FailoverRoute {
                id: Some("two".into()),
                source: "fast-shared".into(),
                fallbacks: vec!["fast-other".into()],
            },
        ],
        ..Default::default()
    };
    save_stored_config_to_path(&config, &host).unwrap();
    let mut gateway = common::Gateway(
        common::tokio_cli(root.path())
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let runtime = wait_for_runtime(&root.path().join("runtime.json"), &mut gateway.0).await;
    let base = format!("http://{}", runtime.bind);
    let api = format!("{base}/mixin/v1");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    let policy = json!({"models":["fast-shared","slow-shared"], "max_concurrent":1,
        "budgets":[{"provider_id":"shared","source":"official","percent":20}]});
    let issue = common::tokio_cli(root.path())
        .args([
            "--no-tui",
            "remote",
            "invite",
            "--url",
            &base,
            "--name",
            "tablet",
            "--limits-json",
            &policy.to_string(),
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        issue.status.success(),
        "{}",
        String::from_utf8_lossy(&issue.stderr)
    );
    let invite: Value = serde_json::from_slice(&issue.stdout).unwrap();
    assert_eq!(invite["meters"][0]["limit"], 2);
    let ticket = invite["link"].as_str().unwrap().split_once('#').unwrap().1;
    let device: Value = client
        .post(format!("{api}/pair"))
        .bearer_auth(ticket)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let key = device["key"].as_str().unwrap();
    let get_json = async |path: &str, key: &str| -> Value {
        client
            .get(format!("{api}/{path}"))
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    };
    let call = |model: &str, credential: &str| {
        client
            .post(format!("{api}/responses"))
            .bearer_auth(credential)
            .json(&json!({"model":model, "input":"hello", "max_output_tokens":32, "stream":true}))
            .send()
    };
    let models = get_json("models", key).await;
    assert_eq!(models["data"].as_array().unwrap().len(), 2);
    assert_eq!(models["providers"].as_array().unwrap().len(), 1);
    for hidden in ["fast-other", "auto/two", "failed-shared"] {
        assert_eq!(
            call(hidden, key).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    let mut slow = call("slow-shared", key)
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(slow.chunk().await.unwrap().is_some());
    // A configuration reload must not make an in-flight slot available.
    host.providers[0].display_name = "Renamed".into();
    save_stored_config_to_path(&config, &host).unwrap();
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        while get_json("models", key).await["providers"][0]["display_name"] != "Renamed" {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        call("fast-shared", key).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    release.notify_one();
    assert!(slow.text().await.unwrap().contains("response.completed"));
    assert!(
        call("fast-shared", key)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );
    assert_eq!(
        call("fast-shared", key).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let quotas = get_json("quotas", key).await;
    assert_eq!(quotas.as_array().unwrap().len(), 1);
    assert_eq!(quotas[0]["used"], 2);
    assert_eq!(quotas[0]["remaining"], 0);

    // An allowed direct target does not grant its otherwise working fallback.
    let restricted = common::tokio_cli(root.path())
        .args([
            "--no-tui",
            "config",
            "keys",
            "create",
            "--name",
            "single",
            "--model",
            "failed-shared",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(restricted.status.success());
    let restricted: Value = serde_json::from_slice(&restricted.stdout).unwrap();
    let blocked = call("failed-shared", restricted["key"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::BAD_GATEWAY);

    // A limited API key is independent of the device and can use both paths.
    let limits = json!({"models":["fast-shared", "failed-shared", "fast-other", "auto/two"],
        "budgets":[{"provider_id":"other","percent":25,"total":800,"unit":"tokens","period":"month"},
                   {"source":"custom","percent":100,"total":3}]});
    let issued = common::tokio_cli(root.path())
        .args([
            "--no-tui",
            "config",
            "keys",
            "create",
            "--name",
            "limited",
            "--json",
            "--limits-json",
            &limits.to_string(),
        ])
        .output()
        .await
        .unwrap();
    assert!(
        issued.status.success(),
        "{}",
        String::from_utf8_lossy(&issued.stderr)
    );
    let grant: Value = serde_json::from_slice(&issued.stdout).unwrap();
    let direct = grant["key"].as_str().unwrap();
    assert_eq!(grant["meters"][0]["source"], "custom");
    assert_eq!(grant["meters"][0]["limit"], 200);
    for path in [
        "usage",
        "usage/daily?days=1",
        "usage/series?window=24h&by_provider=true",
    ] {
        assert_eq!(get_json(path, direct).await, json!([]));
    }
    let hidden = client
        .get(format!("{base}/v1/models/slow-shared"))
        .header("x-api-key", direct)
        .send()
        .await
        .unwrap();
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        client
            .get(format!("{base}/v1/usage/turns"))
            .bearer_auth(direct)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let chat = client.post(format!("{base}/v1/chat/completions")).header("x-api-key",direct)
        .json(&json!({"model":"fast-other","messages":[{"role":"user","content":"hello"}],"max_tokens":32}))
        .send().await.unwrap();
    assert_eq!(chat.status(), StatusCode::OK);
    // No polling: the next read after completion must see the actual charge.
    let rows = get_json("quotas", direct).await;
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|row| row["provider_id"] == "other" && row["used"] == 15)
    );
    assert_eq!(get_json("usage", direct).await[0]["request_count"], 1);
    assert_eq!(
        get_json("usage/daily?days=1", direct).await[0]["request_count"],
        1
    );
    let series = get_json("usage/series?window=24h&by_provider=true", direct).await;
    assert_eq!(series[0]["requests"], 1);
    assert_eq!(series[0]["provider_id"], "other");
    // An authorized fallback debits the real provider, as well as the
    // per-grant attempt budget for both upstream attempts.
    assert!(
        call("failed-shared", direct)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("response.completed")
    );
    let by_provider = get_json("usage", direct).await;
    assert!(
        by_provider
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["provider_id"] == "other" && r["request_count"] == 2)
    );
    assert_eq!(
        call("fast-other", direct).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let revoke = common::tokio_cli(root.path())
        .args([
            "--no-tui",
            "config",
            "keys",
            "revoke",
            grant["id"].as_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert!(revoke.status.success());
    assert_eq!(
        call("fast-other", direct).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    vendor.abort();
}
