mod common;

use axum::{
    Json, Router,
    http::{StatusCode, header},
    routing::{get, post},
};
use codex_mixin::config::{
    FailoverRoute, StoredGatewayConfig, load_stored_config_from_path, save_stored_config_to_path,
};
use codex_mixin::provider::{ProviderModel, ProviderModelSource, ProviderPreset};
use serde_json::Value;

#[test]
fn interface_exposes_provider_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let output = common::cli(directory.path())
        .args(["--no-tui", "interface", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let interface: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(interface["capabilities"]["model_ordering"], true);
    let catalog = &interface["provider_catalog"];
    let presets = catalog["presets"]
        .as_array()
        .expect("CLI must describe its provider presets");
    assert_eq!(presets.len(), ProviderPreset::ALL.len());
    for preset in ProviderPreset::ALL {
        let entry = presets
            .iter()
            .find(|entry| entry["id"] == preset.as_str())
            .unwrap();
        assert_eq!(entry["display_name"], preset.spec().display_name);
        assert!(entry["api_key_required"].is_boolean());
        assert!(entry["custom_endpoint"].is_boolean());
        assert!(entry["quota_username_required"].is_boolean());
        assert!(entry["quota_credentials_required"].is_boolean());
    }
    let go = presets
        .iter()
        .find(|entry| entry["id"] == "opencode-go")
        .unwrap();
    assert_eq!(go["api_key_required"], true);
    assert_eq!(go["quota_credentials_required"], false);
    let agy = presets.iter().find(|entry| entry["id"] == "agy").unwrap();
    assert_eq!(agy["auth_mode"], "local_oauth");
    assert_eq!(agy["api_key_required"], false);
    assert!(presets.iter().all(|entry| entry["id"] != "agy-business"));
    let protocols = catalog["protocols"].as_array().unwrap();
    assert!(protocols.iter().any(|entry| entry["id"] == "google_gemini"));
    assert!(
        presets
            .iter()
            .any(|entry| entry["id"] == catalog["default_preset"])
    );
}

#[tokio::test]
async fn discovery_keeps_relay_token_limits_in_the_client_catalog() {
    let app = Router::new().route(
        "/v1/models",
        get(|| async {
            // Preserve the relay's exact numeric lexemes, including exponents
            // and a fraction that would round to an integer in f64.
            ([(header::CONTENT_TYPE, "application/json")], r#"{"data":[
                {"id":"heron","max_input_tokens":600000,"max_output_tokens":65536,"supports_image":false},
                {"id":"swift","context_window":0,"context_length":65536,"max_input_tokens":32000,
                 "max_output_tokens":1.5,"max_tokens":0,"max_completion_tokens":2048},
                {"id":"finch","context_window":null,"context_window":128000,"context_length":64000,"max_input_tokens":32000,
                 "max_output_tokens":8192,"max_tokens":4096},
                {"id":"rook","context_length":"64000","max_input_tokens":18446744073709551615,
                 "max_output_tokens":-1,"max_output_length":4096},
                {"id":"hawk","context_window":18446744073709551615,"context_length":6e5,
                 "max_output_tokens":9223372036854775808,"max_tokens":65536.0},
                {"id":"tern","context_window":8.0000000000000001,"context_length":1e400,"max_input_tokens":600000.0,
                 "max_output_tokens":1e400,"max_tokens":1e99,"max_completion_tokens":81920e-1},
                {"id":"kite","context_window":9223372036854775807}
            ]}"#)
        }),
    )
    .route(
        "/v1/responses",
        post(|Json(request): Json<Value>| async move {
            assert_eq!(request["model"], "heron");
            assert!(request.get("input").is_none());
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error":{"message":"missing input"}})),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let metadata = root.join("metadata.json");
    // The metadata fallback disagrees with the relay's advertised limit.
    std::fs::write(
        &metadata,
        r#"{"fixture":{"models":{"heron":{"limit":{"context":1000000,"output":128000}}}}}"#,
    )
    .unwrap();
    let mut relay = ProviderPreset::Custom.create("relay", "fixture");
    relay.quota_url = Some(format!("{base_url}/quota"));
    relay.base_url = base_url;
    let mut other = ProviderPreset::Custom.create("other", "fixture");
    other.base_url = "http://127.0.0.1:9".to_owned();
    other.model_source = ProviderModelSource::Static;
    other.selected_models = vec!["heron".to_owned()];
    other.cached_models = vec![ProviderModel {
        id: "heron".to_owned(),
        context_window: Some(32000),
        supports_image: Some(true),
        ..Default::default()
    }];
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: vec![relay, other],
            ..Default::default()
        },
    )
    .unwrap();

    let run = async |args: &[&str]| {
        let output = common::tokio_cli(root)
            .env("CODEX_GATEWAY_MODEL_METADATA", &metadata)
            .arg("--no-tui")
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    // Both automatic protocol detection and a configured refresh must accept
    // a catalog containing a limit outside the range of f64.
    let probe: Value =
        serde_json::from_slice(&run(&["providers", "test", "relay", "--json"]).await).unwrap();
    assert_eq!(probe["mode"], "models_endpoint");
    assert_eq!(probe["model_count"], 7);
    assert_eq!(probe["paid_inference_performed"], false);
    run(&["providers", "discover", "relay"]).await;
    server.abort();
    let listed = run(&["models", "--json"]).await;
    let models: Vec<Value> = serde_json::from_slice(&listed).unwrap();
    let model = |id: &str| models.iter().find(|model| model["id"] == id).unwrap();
    assert_eq!(model("heron-relay")["owned_by"], "relay");
    assert_eq!(model("heron-relay")["context_window"], 600000);
    assert_eq!(model("heron-relay")["max_output_tokens"], 65536);
    assert_eq!(model("heron-relay")["supports_image"], false);
    assert_eq!(model("heron-other")["context_window"], 32000);
    assert_eq!(model("heron-other")["supports_image"], true);
    assert_eq!(model("swift-relay")["context_window"], 65536);
    assert_eq!(model("swift-relay")["max_output_tokens"], 2048);
    assert_eq!(model("finch-relay")["context_window"], 128000);
    assert_eq!(model("finch-relay")["max_output_tokens"], 8192);
    assert!(model("rook-relay").get("context_window").is_none());
    assert!(model("rook-relay").get("max_output_tokens").is_none());
    assert!(model("rook-relay").get("supports_image").is_none());
    assert_eq!(model("hawk-relay")["context_window"], 600000);
    assert_eq!(model("hawk-relay")["max_output_tokens"], 65536);
    assert_eq!(model("tern-relay")["context_window"], 600000);
    assert_eq!(model("tern-relay")["max_output_tokens"], 8192);
    assert_eq!(model("kite-relay")["context_window"], i64::MAX);

    // One oversized window would prevent Codex from reading the entire list.
    #[derive(serde::Deserialize)]
    struct Catalog {
        models: Vec<CodexModel>,
    }
    #[derive(serde::Deserialize)]
    struct CodexModel {
        slug: String,
        context_window: Option<i64>,
        max_context_window: Option<i64>,
    }
    let catalog: Catalog = serde_json::from_slice(&run(&["catalog"]).await).unwrap();
    assert_eq!(catalog.models.len(), models.len());
    for (slug, window) in [
        ("heron-relay", 600000),
        ("heron-other", 32000),
        ("hawk-relay", 600000),
        ("tern-relay", 600000),
        ("kite-relay", i64::MAX),
    ] {
        let entry = catalog.models.iter().find(|m| m.slug == slug).unwrap();
        assert_eq!(entry.context_window, Some(window), "{slug}");
        assert_eq!(entry.max_context_window, Some(window), "{slug}");
    }
}

#[tokio::test]
async fn catalog_error_preserves_selected_models_and_enabled_routes() {
    // The alias is valid, but accepting this HTTP 200 error as a new
    // catalog would remove both members of the saved failover route.
    let app = Router::new().route(
        "/v1/models",
        get(|| async {
            (
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"error":{"code":"catalog_denied","message":"fixture-key"},
                    "data":[{"id":"tern","context_window":1e400,"max_input_tokens":600000}]}"#,
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut relay = ProviderPreset::Custom.create("relay", "fixture-key");
    relay.base_url = format!("http://{}", listener.local_addr().unwrap());
    relay.quota_url = Some(format!("{}/quota", relay.base_url));
    relay.models_refreshed_at_ms = Some(1);
    relay.selected_models = vec!["heron".to_owned(), "swift".to_owned()];
    relay.cached_models = ["heron", "swift", "finch"]
        .into_iter()
        .map(|id| ProviderModel {
            id: id.to_owned(),
            context_window: Some(32000),
            ..Default::default()
        })
        .collect();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let path = root.join("config.json");
    save_stored_config_to_path(
        &path,
        &StoredGatewayConfig {
            providers: vec![relay],
            failover_routes: vec![FailoverRoute {
                id: Some("relay-route".to_owned()),
                source: "heron-relay".to_owned(),
                fallbacks: vec!["swift-relay".to_owned()],
            }],
            ..Default::default()
        },
    )
    .unwrap();
    let before = load_stored_config_from_path(&path).unwrap().unwrap();
    for action in ["test", "discover"] {
        let rejected = common::tokio_cli(root)
            .args(["--no-tui", "providers", action, "relay"])
            .output()
            .await
            .unwrap();
        assert!(
            !rejected.status.success(),
            "{action} accepted an error catalog"
        );
        let stderr = String::from_utf8_lossy(&rejected.stderr);
        assert!(stderr.contains("catalog_denied"), "{action}: {stderr}");
        assert!(!stderr.contains("fixture-key"));
    }
    server.abort();
    let mut after = load_stored_config_from_path(&path).unwrap().unwrap();
    let error = after.providers[0].models_refresh_error.take().unwrap();
    assert!(error.contains("catalog_denied"));
    assert!(!error.contains("fixture-key"));
    assert_eq!(after.providers, before.providers);
    assert_eq!(after.failover_routes, before.failover_routes);
    assert!(after.disabled_routes.is_empty());

    let routes = common::tokio_cli(root)
        .args(["--no-tui", "route", "list", "--json"])
        .output()
        .await
        .unwrap();
    assert!(
        routes.status.success(),
        "{}",
        String::from_utf8_lossy(&routes.stderr)
    );
    let routes: Value = serde_json::from_slice(&routes.stdout).unwrap();
    let route = &routes["routes"][0];
    assert_eq!(route["model"], "auto/relay-route");
    assert_eq!(route["enabled"], true);
    assert!(route.get("missing_models").is_none());
}
