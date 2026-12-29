mod common;
// Run the desktop's CLI compatibility fallback on the actual JSON without
// bringing GPUI into the gateway workspace.
#[path = "../desktop/src/quota_window.rs"]
mod desktop_quota_window;

use codex_mixin::provider::{
    ProviderModel, ProviderModelSource, ProviderPreset, apply_discovered_models,
};

#[tokio::test]
async fn agy_share_selects_the_weekly_gemini_family_without_token_totals() {
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let quota=Router::new().route("/v1internal:retrieveUserQuotaSummary",post(||async{
        Json(json!({"groups":[
          {"displayName":"Gemini Models","buckets":[
            {"bucketId":"gemini-5h","window":"5h","remainingFraction":0.1,"resetTime":"2099-01-01T00:00:00Z"},
            {"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.8069272,"resetTime":"2099-01-07T00:00:00Z"}
          ]},
          {"displayName":"Claude and GPT Models","buckets":[
            {"bucketId":"3p-weekly","window":"weekly","remainingFraction":1.0}
          ]}
        ]}))
    }));
    let server = tokio::spawn(async move { axum::serve(listener, quota).await.unwrap() });
    let mut agy = ProviderPreset::Agy.create("personal", "fixture-only");
    agy.base_url = format!("http://{address}");
    agy.cached_models = vec![
        model("gemini-4-neon"),
        model("gemini-4-hydrogen"),
        model("claude-test"),
    ];
    agy.selected_models = agy.cached_models.iter().map(|m| m.id.clone()).collect();
    agy.models_refreshed_at_ms = Some(1);
    let config = codex_mixin::config::StoredGatewayConfig {
        providers: vec![agy],
        ..Default::default()
    };
    codex_mixin::config::save_stored_config_to_path(&root.path().join("config.json"), &config)
        .unwrap();
    let invite = async |ids: &[&str], window: &str| {
        let policy = json!({"models":ids,"max_concurrent":2,"budgets":[{"source":"sampled",
            "provider_id":"personal","quota_id":window,"percent":50}]});
        common::tokio_cli(root.path())
            .args([
                "--no-tui",
                "remote",
                "invite",
                "--name",
                "client",
                "--url",
                "https://example.invalid",
                "--json",
                "--limits-json",
                &policy.to_string(),
            ])
            .output()
            .await
            .unwrap()
    };
    let selected = ["gemini-4-hydrogen-personal", "gemini-4-neon-personal"];
    let output = invite(&selected, "gemini-weekly").await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let issued: Value = serde_json::from_slice(&output.stdout).unwrap();
    let meter = &issued["meters"][0];
    assert_eq!(meter["label"], "Gemini 7d");
    assert_eq!(meter["quota_id"], "gemini-weekly");
    assert_eq!(meter["estimated"], true);
    assert_eq!(meter["remaining"].as_f64(), Some(50.0));
    assert_eq!(meter["used"].as_f64(), Some(0.0));
    assert_eq!(issued["limits"]["models"], json!(selected));
    assert_eq!(issued["limits"]["budgets"][0]["unit"], "percent");
    assert!(
        !invite(&["claude-test-personal"], "gemini-weekly")
            .await
            .status
            .success()
    );
    assert!(!invite(&selected, "not-a-window").await.status.success());
    let devices = common::tokio_cli(root.path())
        .args(["--no-tui", "remote", "devices", "--json"])
        .output()
        .await
        .unwrap();
    let rows: Value = serde_json::from_slice(&devices.stdout).unwrap();
    assert_eq!(rows["devices"].as_array().unwrap().len(), 1);
    server.abort();
}

fn model(id: &str) -> ProviderModel {
    ProviderModel {
        id: id.to_owned(),
        display_name: Some(id.to_owned()),
        ..Default::default()
    }
}

#[test]
fn agy_config_remains_legacy_readable() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum LegacySource {
        OpenAiCompatible { path: String },
        BaiduOneApi,
        AwsBedrock,
        Static,
    }
    let provider = ProviderPreset::Agy.create("agy", "");
    let stored = serde_json::to_value(&provider).unwrap();
    let source = serde_json::from_value::<LegacySource>(stored["model_source"].clone())
        .expect("AGY configuration must remain readable by the installed CLI");
    match source {
        LegacySource::Static => {}
        LegacySource::OpenAiCompatible { path } => panic!("unexpected HTTP source {path}"),
        _ => panic!("unexpected model source"),
    }
}

#[test]
fn transient_source_is_read_but_not_written() {
    let source: ProviderModelSource =
        serde_json::from_value(serde_json::json!({"kind":"antigravity"})).unwrap();
    assert_eq!(
        serde_json::to_value(source).unwrap(),
        serde_json::json!({"kind":"static"})
    );
}

#[test]
fn config_load_preserves_refresh_and_selection() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.json");
    let mut provider = ProviderPreset::Agy.create("agy", "");
    provider.cached_models = vec![model("current")];
    provider.selected_models = vec!["current".to_owned(), "unavailable".to_owned()];
    provider.models_refreshed_at_ms = Some(12345);
    let config = codex_mixin::config::StoredGatewayConfig {
        providers: vec![provider.clone()],
        ..Default::default()
    };
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    for _ in 0..2 {
        let loaded = codex_mixin::config::load_stored_config_from_path(&path)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.providers[0].models_refreshed_at_ms, Some(12345));
        assert_eq!(
            loaded.providers[0].selected_models,
            provider.selected_models
        );
        assert_eq!(loaded.providers[0].cached_models.len(), 1);
    }
}

#[test]
fn agy_requires_live_discovery() {
    let provider = ProviderPreset::Agy.create("agy", "");
    assert_eq!(provider.model_source, ProviderModelSource::Static);
    assert!(
        provider.cached_models.is_empty(),
        "static seeds must not impersonate discovery"
    );
}

#[test]
fn agy_preserves_selection_intent() {
    let mut provider = ProviderPreset::Agy.create("agy", "");
    provider.model_order = codex_mixin::provider::ModelOrder::Manual;
    provider.cached_models = vec![model("kept"), model("gone")];
    provider.selected_models = vec!["kept".to_owned(), "gone".to_owned()];
    provider.models_refreshed_at_ms = Some(1);
    let changes =
        apply_discovered_models(&mut provider, vec![model("kept"), model("new")]).unwrap();
    assert_eq!(provider.selected_models, ["kept", "gone"]);
    assert_eq!(changes.added, ["new"]);
    assert_eq!(changes.removed, ["gone"]);
    assert!(changes.auto_selected.is_empty());
    apply_discovered_models(&mut provider, vec![model("kept"), model("gone")]).unwrap();
    assert_eq!(provider.selected_models, ["kept", "gone"]);
}

#[test]
fn empty_catalog_stops_routing() {
    let mut provider = ProviderPreset::Agy.create("agy", "");
    provider.cached_models = vec![model("gone")];
    provider.selected_models = vec!["gone".to_owned()];
    provider.models_refreshed_at_ms = Some(1);
    apply_discovered_models(&mut provider, vec![]).unwrap();
    assert_eq!(provider.selected_models, ["gone"]);
    assert_eq!(
        codex_mixin::provider::ProviderRegistry::new(vec![provider])
            .unwrap()
            .routable_models()
            .count(),
        0
    );
}

#[test]
fn model_rename_keeps_identity() {
    let mut provider = ProviderPreset::Agy.create("agy", "");
    provider.cached_models = vec![model("kept")];
    provider.selected_models = vec!["kept".to_owned()];
    let mut updated = model("kept");
    updated.display_name = Some("New display name".to_owned());
    let changes = apply_discovered_models(&mut provider, vec![updated]).unwrap();
    assert_eq!(changes.updated, ["kept"]);
    assert_eq!(provider.selected_models, ["kept"]);
    assert!(changes.removed.is_empty());
}

#[tokio::test]
async fn explicit_keys_use_remote_models() {
    use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    let reply = Arc::new(Mutex::new(
        json!({"models":{"future-id":{"displayName":"Future model"}}}),
    ));
    async fn models(State(reply): State<Arc<Mutex<Value>>>, headers: HeaderMap) -> Json<Value> {
        assert_eq!(headers["authorization"], "Bearer configured-key");
        Json(reply.lock().unwrap().clone())
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/v1internal:fetchAvailableModels", post(models))
        .with_state(reply.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut provider = ProviderPreset::Agy.create("agy", "configured-key");
    provider.base_url = format!("http://{address}");
    let client = reqwest::Client::new();
    let models = codex_mixin::provider::discover_provider_models(&client, &provider)
        .await
        .unwrap();
    assert_eq!(models[0].id, "future-id");
    *reply.lock().unwrap() = json!({"models":null});
    assert!(
        codex_mixin::provider::discover_provider_models(&client, &provider)
            .await
            .is_err()
    );
    *reply.lock().unwrap() = json!({"models":{}});
    assert!(
        codex_mixin::provider::discover_provider_models(&client, &provider)
            .await
            .unwrap()
            .is_empty()
    );
    server.abort();
}

#[tokio::test]
async fn agent_model_groups_restore_tool_capabilities() {
    use axum::{Json, Router, routing::post};
    use serde_json::json;
    // Sanitized fetchAvailableModels shape: agent membership is separate
    // from model flags; image and completion models share the directory.
    let report = json!({
        "models": {
            "gemini-3.8-flash-high": {"displayName":"Gemini", "supportsImages":true},
            "claude-sonnet-4-6": {"displayName":"Claude"},
            "default-agent": {},
            "explicit-false": {"supports_function_tools":false},
            "explicit-true": {"supports_function_tools":true},
            "image-model": {},
            "tab-model": {},
            "unknown-model": {}
        },
        "agentModelSorts": [{"displayName":"Recommended", "groups":[
            {"modelIds":["gemini-3.8-flash-high", "explicit-false"]},
            {"modelIds":["claude-sonnet-4-6"]}
        ]}],
        "defaultAgentModelId":"default-agent",
        "imageGenerationModelIds":["image-model"],
        "tabModelIds":["tab-model"]
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1internal:fetchAvailableModels",
        post(move || async move { Json(report) }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut provider = ProviderPreset::Agy.create("agy", "fixture-key");
    provider.base_url = format!("http://{address}");
    let models =
        codex_mixin::provider::discover_provider_models(&reqwest::Client::new(), &provider)
            .await
            .unwrap();
    apply_discovered_models(&mut provider, models).unwrap();
    let serialized = serde_json::to_value(&provider).unwrap();
    for (id, expected) in [
        ("gemini-3.8-flash", Some(true)),
        ("claude-sonnet-4-6", Some(true)),
        ("default-agent", Some(true)),
        ("explicit-false", Some(false)),
        ("explicit-true", Some(true)),
        ("image-model", None),
        ("tab-model", None),
        ("unknown-model", None),
    ] {
        let model = serialized["cached_models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["id"] == id)
            .unwrap();
        assert_eq!(model["supports_function_tools"].as_bool(), expected, "{id}");
    }
    let folded = serialized["cached_models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "gemini-3.8-flash")
        .unwrap();
    assert_eq!(folded["aliases"], json!(["gemini-3.8-flash-high"]));
    server.abort();
}

#[tokio::test]
async fn quota_cli_returns_dynamic_rows() {
    use axum::{Json, Router, http::HeaderMap, routing::post};
    use serde_json::{Value, json};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // The summary may omit bucket display names or disable only one window.
    // Synthetic readings follow the shapes in yetone/magpie's Google tests.
    let app = Router::new().route(
        "/v1internal:retrieveUserQuotaSummary",
        post(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer configured-key");
            Json(json!({"groups":[
                {"displayName":"Future family","buckets":[
                    {"bucketId":"future.daily","displayName":"Daily","remainingFraction":0.42,"resetTime":"2026-10-16T00:00:00Z"}
                ]},
                {"displayName":"Gemini Models","buckets":[
                    {"bucketId":"gemini-5h","window":"5h","remainingFraction":0.0,"resetTime":"2099-01-01T05:00:00Z"},
                    {"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.01},
                    {"bucketId":"gemini-paused","window":"weekly","disabled":true},
                    {"bucketId":"gemini-legacy","displayName":"Weekly Limit","enabled":false}
                ]},
                {"displayName":"Gemini 4 Argon","buckets":[
                    {"bucketId":"gemini-argon","window":"weekly","displayName":"Gemini 4 Argon Weekly Limit","remainingFraction":0.25},
                    {"bucketId":"gemini-legacy-week","displayName":"Gemini 4 Argon Weekly Limit","remainingFraction":0.5},
                    {"bucketId":"gemini-explicit","window":"5h","displayName":"Gemini 4 Argon Weekly Limit","remainingFraction":0.75}
                ]},
                {"displayName":"Weekly","buckets":[
                    {"bucketId":"legacy-label","displayName":"Limit Remaining","remainingFraction":0.3}
                ]},
                {"displayName":"Other Models","buckets":[
                    {"window":"15h","remainingFraction":0.5},
                    {"bucketId":"other-legacy","displayName":"Other Models 15h Limit","remainingFraction":0.5},
                    {"bucketId":"other-boundary","displayName":"Otherwise Weekly Limit","remainingFraction":0.5},
                    {"displayName":"Otherwise Weekly Limit","remainingFraction":0.5},
                    {"bucketId":"biweekly","window":"biweekly","remainingFraction":0.5},
                    {"bucketId":"bimonthly","displayName":"Bimonthly","remainingFraction":0.5},
                    {"bucketId":"legacy-5h","displayName":"Allowance","remainingFraction":0.6},
                    {"bucketId":"legacy.7d","displayName":"Allowance","remainingFraction":0.4},
                    {"bucketId":"legacy-weekly","displayName":"Allowance","remainingFraction":0.4},
                    {"bucketId":"legacy_17d","displayName":"Allowance","remainingFraction":0.8},
                    {"bucketId":"old-5h","window":"weekly","remainingFraction":0.75},
                    {"bucketId":"special","remainingFraction":1.0},
                    {"bucketId":"weekly","displayName":"Weekly Limit Remaining","remainingFraction":0.75}
                ]}
            ]}))
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let output = tokio::task::spawn_blocking(move || {
        let directory = tempfile::tempdir().unwrap();
        let mut provider = ProviderPreset::Agy.create("agy", "configured-key");
        provider.base_url = format!("http://{address}");
        let config = codex_mixin::config::StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        };
        let path = directory.path().join("config.json");
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let mut command = common::cli(directory.path());
        codex_mixin::platform::set_home_env(&mut command, directory.path());
        command
            .args(["--no-tui", "quota", "--provider", "agy", "--json"])
            .env("CODEX_GATEWAY_CONFIG", path)
            .env("CODEX_HOME", directory.path().join("codex-home"))
            .env("PATH", "")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows.len(), 20, "{rows:?}");
    let row = |id: &str| rows.iter().find(|row| row["quota_id"] == id).unwrap();
    let daily = row("future.daily");
    assert_eq!(daily["model_prefixes"], json!([]));
    assert_eq!(row("gemini-weekly")["remaining"], 1.0);
    assert_eq!(row("gemini-weekly")["model_prefixes"], json!(["gemini-"]));
    assert_eq!(daily["remaining"], 42.0);
    assert_eq!(daily["unit"], "percent");
    assert_eq!(daily["source"], "agy_oauth");
    assert_eq!(daily["reset_at"], "2026-10-16T00:00:00Z");
    let five = row("gemini-5h");
    assert_eq!(five["label"], "Gemini 5h");
    assert_eq!(five["window_seconds"], 18_000);
    assert_eq!(five["remaining"], 0.0);
    assert_eq!(five["reset_at"], "2099-01-01T05:00:00Z");
    let argon = row("gemini-argon");
    assert_eq!(argon["label"], "Gemini 4 Argon 7d");
    assert_eq!(argon["window_seconds"], 604_800);
    assert_eq!(argon["remaining"], 25.0);
    assert_eq!(argon["reset_at"], Value::Null);
    assert_eq!(row("gemini-legacy-week")["label"], "Gemini 4 Argon 7d");
    assert_eq!(row("gemini-legacy-week")["window_seconds"], 604_800);
    assert_eq!(row("gemini-explicit")["label"], "Gemini 4 Argon 5h");
    assert_eq!(row("gemini-explicit")["window_seconds"], 18_000);
    assert_eq!(row("Other Models/15h")["label"], "Other 15h");
    assert_eq!(row("Other Models/15h")["window_seconds"], Value::Null);
    assert_eq!(row("other-legacy")["label"], "Other 15h");
    assert_eq!(row("other-legacy")["window_seconds"], Value::Null);
    assert_eq!(row("other-boundary")["label"], "Other Otherwise Weekly");
    assert_eq!(row("other-boundary")["window_seconds"], Value::Null);
    let generated_id = "Other Models/Otherwise Weekly Limit";
    assert_eq!(row(generated_id)["label"], row("other-boundary")["label"]);
    assert_eq!(row(generated_id)["window_seconds"], Value::Null);
    assert_eq!(row("biweekly")["label"], "Other biweekly");
    assert_eq!(row("biweekly")["window_seconds"], Value::Null);
    assert_eq!(row("special")["label"], "Other special");
    assert_eq!(row("special")["window_seconds"], Value::Null);
    assert_eq!(row("weekly")["label"], "Other 7d");
    assert_eq!(row("weekly")["window_seconds"], 604_800);
    let desktop_seconds = |id: &str| {
        let entry = row(id);
        desktop_quota_window::infer_seconds(
            entry["window_seconds"].as_u64(),
            entry["quota_id"].as_str(),
            entry["label"].as_str().unwrap(),
        )
    };
    assert_eq!(desktop_seconds("Other Models/15h"), None);
    assert_eq!(desktop_seconds("legacy_17d"), None);
    assert_eq!(desktop_seconds("biweekly"), None);
    assert_eq!(desktop_seconds("bimonthly"), None);
    assert_eq!(desktop_seconds("other-boundary"), None);
    assert_eq!(desktop_seconds(generated_id), None);
    assert_eq!(desktop_seconds("legacy-5h"), Some(18_000));
    assert_eq!(desktop_seconds("legacy.7d"), Some(604_800));
    assert_eq!(desktop_seconds("legacy-weekly"), Some(604_800));
    assert_eq!(row("legacy-label")["label"], "Weekly");
    assert_eq!(row("legacy-label")["window_seconds"], Value::Null);
    assert_eq!(desktop_seconds("legacy-label"), Some(604_800));
    assert_eq!(desktop_seconds("old-5h"), Some(604_800));
    assert_eq!(desktop_seconds("gemini-explicit"), Some(18_000));
    server.abort();
}

#[cfg(unix)]
#[test]
fn failed_refresh_retains_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("agy");
    std::fs::write(&executable, "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 1.3.5; exit 0; fi\nprintf '%s' '{\"status\":\"FAILURE\"}'\n").unwrap();
    codex_mixin::platform::make_private_executable(&executable).unwrap();
    let mut provider = ProviderPreset::Agy.create("agy", "");
    provider.cached_models = vec![model("kept")];
    provider.selected_models = vec!["kept".to_owned()];
    provider.models_refreshed_at_ms = Some(12345);
    let config = codex_mixin::config::StoredGatewayConfig {
        providers: vec![provider],
        ..Default::default()
    };
    let config_path = directory.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let mut paths = vec![directory.path().to_path_buf()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let mut command = common::cli(directory.path());
    codex_mixin::platform::set_home_env(&mut command, directory.path());
    let output = command
        .args(["--no-tui", "providers", "discover", "agy"])
        .env("CODEX_GATEWAY_CONFIG", &config_path)
        .env("CODEX_HOME", directory.path().join("codex-home"))
        .env("PATH", std::env::join_paths(paths).unwrap())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let loaded = codex_mixin::config::load_stored_config_from_path(&config_path)
        .unwrap()
        .unwrap();
    assert_eq!(loaded.providers[0].cached_models[0].id, "kept");
    assert_eq!(loaded.providers[0].selected_models, ["kept"]);
    assert_eq!(loaded.providers[0].models_refreshed_at_ms, Some(12345));
    assert!(loaded.providers[0].models_refresh_error.is_some());
}

#[tokio::test]
#[ignore = "requires saved AGY OAuth credentials; direct read-only HTTP, no inference"]
async fn live_agy_account_reports() {
    let provider = ProviderPreset::Agy.create("agy", "");
    let models =
        codex_mixin::provider::discover_provider_models(&reqwest::Client::new(), &provider)
            .await
            .unwrap();
    let windows = codex_mixin::provider::fetch_agy_quota(&provider)
        .await
        .unwrap();
    assert!(!models.is_empty());
    assert!(!windows.is_empty());
    println!(
        "AGY native reports: {} models, {} measured quota windows",
        models.len(),
        windows.len()
    );
}

#[tokio::test]
async fn agy_directory_folds_effort_variants() {
    use axum::{Json, Router, routing::post};
    use serde_json::json;
    let report = json!({
        "models": {
            "gemini-4-neon-low": {"displayName": "Gemini 4 Neon (Low)", "context_window": 1000, "supports_image": true},
            "gemini-4-neon-medium": {"displayName": "Gemini 4 Neon (Medium)", "context_window": 2000, "supports_thinking": true},
            "gemini-4-neon-high": {"displayName": "Gemini 4 Neon (High)", "context_window": 1500, "max_output_tokens": 500},
            "gemini-4-neon-xhigh": {"displayName": "Gemini 4 Neon (XHigh)", "context_window": 1800, "max_output_tokens": 900, "supports_web_search": true},
            "gemini-4-carbon-low": {"displayName": "Gemini 4 Carbon (Low)"},
            "gemini-4-carbon-high": {"displayName": "Gemini 4 Carbon (High)"},
            "gemini-pro-orchestrator": {"displayName": "Gemini Pro Orchestrator"}
        },
        "agentModelSorts": [{"displayName": "Recommended", "groups": [{"modelIds": ["gemini-4-neon-high"]}]}]
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1internal:fetchAvailableModels",
        post(move || {
            let report = report.clone();
            async move { Json(report) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut provider = ProviderPreset::Agy.create("agy", "fixture-key");
    provider.base_url = format!("http://{address}");
    provider.selected_models = vec![
        "gemini-4-neon-high".to_owned(),
        "gemini-4-carbon-high".to_owned(),
        "gemini-4-neon-low".to_owned(),
    ];
    provider.quota_warmup = Some(codex_mixin::provider::QuotaWarmupPolicy {
        enabled: true,
        local_times: vec!["09:00".to_owned()],
        model: Some("gemini-4-neon-high".to_owned()),
    });
    provider.codex_thread_title_model = Some("gemini-4-neon-high".to_owned());
    provider.auto_review_model = Some("gemini-4-carbon-high".to_owned());
    provider
        .model_context_overrides
        .insert("gemini-4-neon-high".to_owned(), 4096);
    let models =
        codex_mixin::provider::discover_provider_models(&reqwest::Client::new(), &provider)
            .await
            .unwrap();
    apply_discovered_models(&mut provider, models).unwrap();

    let neon = provider
        .cached_models
        .iter()
        .find(|model| model.id == "gemini-4-neon")
        .expect("folded neon model");
    assert_eq!(
        neon.aliases,
        [
            "gemini-4-neon-low",
            "gemini-4-neon-medium",
            "gemini-4-neon-high",
            "gemini-4-neon-xhigh",
        ]
    );
    assert_eq!(neon.display_name.as_deref(), Some("Gemini 4 Neon"));
    assert_eq!(neon.context_window, Some(4096));
    assert_eq!(neon.max_output_tokens, Some(900));
    assert_eq!(neon.supports_image, Some(true));
    assert_eq!(neon.supports_thinking, Some(true));
    assert_eq!(neon.supports_web_search, Some(true));
    assert_eq!(neon.supports_function_tools, Some(true));
    let carbon = provider
        .cached_models
        .iter()
        .find(|model| model.id == "gemini-4-carbon")
        .expect("folded carbon model");
    assert_eq!(
        carbon.aliases,
        ["gemini-4-carbon-low", "gemini-4-carbon-high"]
    );
    assert_eq!(carbon.display_name.as_deref(), Some("Gemini 4 Carbon"));
    let orchestrator = provider
        .cached_models
        .iter()
        .find(|model| model.id == "gemini-pro-orchestrator")
        .expect("orchestrator model");
    assert_eq!(orchestrator.aliases, ["gemini-pro-orchestrator"]);
    assert_eq!(
        orchestrator.display_name.as_deref(),
        Some("Gemini Pro Orchestrator")
    );
    assert!(
        provider
            .cached_models
            .iter()
            .all(|model| model.id != "gemini-4-neon-high")
    );
    assert_eq!(provider.selected_models.len(), 2);
    assert!(
        provider
            .selected_models
            .iter()
            .any(|id| id == "gemini-4-neon")
    );
    assert!(
        provider
            .selected_models
            .iter()
            .any(|id| id == "gemini-4-carbon")
    );
    assert_eq!(
        provider
            .quota_warmup
            .as_ref()
            .and_then(|policy| policy.model.as_deref()),
        Some("gemini-4-neon")
    );
    assert_eq!(
        provider.codex_thread_title_model.as_deref(),
        Some("gemini-4-neon")
    );
    assert_eq!(
        provider.auto_review_model.as_deref(),
        Some("gemini-4-carbon")
    );
    assert_eq!(
        provider
            .model_context_overrides
            .get("gemini-4-neon")
            .copied(),
        Some(4096)
    );
    assert!(
        !provider
            .model_context_overrides
            .contains_key("gemini-4-neon-high")
    );
    server.abort();
}
