//! Managing providers and reading catalogs do not authorize paid inference.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::routing::{get, post};
use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::{
    CONFIG_VERSION, ModelSelectionMode, ProviderDefinition, ProviderModel, ProviderPreset,
    ProviderProtocol,
};
use serde_json::json;

mod common;

#[tokio::test(flavor = "multi_thread")]
async fn selection_syncs_without_probes() {
    let (address, completions) = spawn_paid_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let codex_home = home.join(".codex");
    std::fs::create_dir_all(&codex_home).unwrap();
    let config_path = home.join(".codex-mixin/config.json");
    let mut provider = ProviderPreset::OpenRouter.create("openrouter", "upstream-key");
    provider.base_url = format!("http://{address}");
    provider.models_refreshed_at_ms = Some(1);
    provider.selected_models = vec!["old-model".to_owned()];
    provider.cached_models = ["old-model", "new-expensive-model"]
        .map(|id| ProviderModel {
            id: id.to_owned(),
            ..ProviderModel::default()
        })
        .to_vec();
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            providers: vec![provider],
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();
    std::fs::write(
        codex_home.join("config.toml"),
        "model_provider = \"codex-mixin-custom\"\nmodel_catalog_json = \"catalog.json\"\n\
         [model_providers.codex-mixin-custom]\nname = \"Codex Mixin\"\n\
         base_url = \"http://127.0.0.1:18787/v1\"\nwire_api = \"responses\"\n",
    )
    .unwrap();
    let catalog_path = codex_home.join("catalog.json");
    std::fs::write(
        &catalog_path,
        b"{\"models\":[{\"slug\":\"old-model-openrouter\"}]}",
    )
    .unwrap();
    let metadata_path = directory.path().join("metadata.json");
    std::fs::write(
        &metadata_path,
        serde_json::to_vec(&json!({"fixture":{"models":{
            "old-model":{"limit":{"context":128000}},
            "new-expensive-model":{"limit":{"context":128000}}
        }}}))
        .unwrap(),
    )
    .unwrap();
    for selected in [Some("new-expensive-model"), Some("old-model"), None] {
        let mut command = common::cli(directory.path());
        command
            .args(["--no-tui", "providers", "select", "openrouter"])
            .env("CODEX_GATEWAY_CONFIG", &config_path)
            .env("CODEX_GATEWAY_MODEL_METADATA", &metadata_path)
            .env("CODEX_HOME", &codex_home);
        if let Some(selected) = selected {
            command.args(["--model", selected]);
        }
        codex_mixin::platform::set_home_env(&mut command, &home);
        let output = tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let catalog: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
        let slugs = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["slug"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            slugs,
            selected
                .map(|selected| format!("{selected}-openrouter"))
                .into_iter()
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(completions.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn managed_catalog_refresh_preserves_web_search_by_provider_slug() {
    let (address, completions) = spawn_paid_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let home = root.join("codex");
    std::fs::create_dir_all(&home).unwrap();
    let providers = ["blue", "green"].map(|id| {
        let mut provider = ProviderPreset::Custom.create(id, "fixture-key");
        provider.base_url = format!("http://{address}");
        provider.model_selection = ModelSelectionMode::All;
        provider.cached_models = vec![ProviderModel {
            id: "shared".into(),
            supports_web_search: Some(id == "blue"),
            supports_tool_search: Some(id == "green"),
            ..Default::default()
        }];
        if id == "green" {
            // A bare model ID can itself be another provider's complete slug.
            provider.cached_models.push(ProviderModel {
                id: "shared-blue".into(),
                ..Default::default()
            });
        }
        provider
    });
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: providers.to_vec(),
            ..Default::default()
        },
    )
    .unwrap();
    let metadata = root.join("metadata.json");
    std::fs::write(&metadata, b"{}").unwrap();
    let settings = "model_provider = 'codex-mixin-custom'\nmodel_catalog_json = 'catalog.json'\n\
                    web_search = 'disabled'\n[model_providers.codex-mixin-custom]\nname = 'Codex Mixin'\n\
                    base_url = 'http://127.0.0.1:18787/v1'\nwire_api = 'responses'\n";
    std::fs::write(home.join("config.toml"), settings).unwrap();
    let catalog_path = home.join("catalog.json");
    std::fs::write(&catalog_path, br#"{"models":[]}"#).unwrap();
    for command in ["catalog", "refresh-codex-catalog"] {
        let output = common::tokio_cli(root)
            .args(["--no-tui", command])
            .env("CODEX_GATEWAY_MODEL_METADATA", &metadata)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = if command == "catalog" {
            output.stdout
        } else {
            std::fs::read(&catalog_path).unwrap()
        };
        let catalog: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let models = catalog["models"].as_array().unwrap();
        let row = |slug: &str| models.iter().find(|model| model["slug"] == slug).unwrap();
        assert_eq!(
            row("shared-blue")["web_search_tool_type"],
            "text",
            "{command}"
        );
        assert!(row("shared-green").get("web_search_tool_type").is_none());
        assert!(
            row("shared-blue-green")
                .get("web_search_tool_type")
                .is_none()
        );
        assert_eq!(row("shared-green")["supports_search_tool"], true);
    }
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        settings
    );
    assert_eq!(completions.load(Ordering::SeqCst), 0);
}

async fn spawn_paid_upstream() -> (SocketAddr, Arc<AtomicUsize>) {
    let completions = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&completions);
    let app = Router::new()
        .route(
            "/v1/models",
            get(|| async {
                axum::Json(json!({"object":"list","data":[
                    {"id":"old-model"},
                    {"id":"new-expensive-model"}
                ]}))
            }),
        )
        .fallback(post(move |uri: axum::http::Uri| {
            let counted = Arc::clone(&counted);
            async move {
                use axum::response::IntoResponse;
                let index = counted.fetch_add(1, Ordering::SeqCst);
                if index == 0 && uri.path() == "/positive-then-unknown" {
                    return (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        common::web_search_sse(),
                    )
                        .into_response();
                }
                match uri.path() {
                    "/unknown-400" => (
                        axum::http::StatusCode::BAD_REQUEST,
                        r#"{"error":{"code":"invalid_model","param":"model"}}"#,
                    ),
                    "/unknown-422" | "/positive-then-unknown" => (
                        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                        r#"{"error":{"code":"invalid_parameter","param":"max_tokens"}}"#,
                    ),
                    "/unsupported-then-unknown" if index > 0 => (
                        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                        r#"{"error":{"code":"invalid_parameter","param":"max_tokens"}}"#,
                    ),
                    "/unsupported-400" | "/unsupported-then-unknown" => (
                        axum::http::StatusCode::BAD_REQUEST,
                        r#"{"error":{"code":"unsupported_tool","param":"tools[0].type"}}"#,
                    ),
                    _ => (axum::http::StatusCode::PAYMENT_REQUIRED, "billed"),
                }
                .into_response()
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, completions)
}

/// Run CLI commands against a config holding only `provider`, and return how
/// many paid completion requests reached its upstream, plus the command output.
async fn provider_commands(
    mut provider: ProviderDefinition,
    commands: &[&[&str]],
) -> (usize, Vec<Vec<u8>>) {
    let (address, completions) = spawn_paid_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("gateway.json");
    provider.base_url = format!("http://{address}");
    provider.models_refreshed_at_ms = Some(1);
    let declared_search = provider
        .cached_models
        .iter()
        .find(|model| model.id == "old-model")
        .and_then(|model| model.supports_web_search);
    provider.cached_models = vec![ProviderModel {
        id: "old-model".to_owned(),
        supports_web_search: declared_search,
        ..ProviderModel::default()
    }];
    if provider.model_selection != ModelSelectionMode::All {
        provider.selected_models = vec!["old-model".to_owned()];
    }
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            config_version: CONFIG_VERSION,
            providers: vec![provider],
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();
    let mut outputs = Vec::new();
    for args in commands {
        let mut command = common::cli(directory.path());
        command
            .arg("--no-tui")
            .args(args.iter())
            .env("CODEX_GATEWAY_CONFIG", &config_path);
        let output = tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        outputs.push(output.stdout);
    }
    (completions.load(Ordering::SeqCst), outputs)
}

#[tokio::test(flavor = "multi_thread")]
async fn providers_that_declare_capabilities_are_never_probed() {
    let mut provider = ProviderPreset::OpenRouter.create("openrouter", "upstream-key");
    provider.enabled = true;
    let (requests, _) = provider_commands(
        provider,
        &[
            &["providers", "discover", "openrouter"],
            &[
                "providers",
                "select",
                "openrouter",
                "--model",
                "new-expensive-model",
            ],
            &["providers", "probe", "openrouter"],
            &["probe-web-search", "--force", "--json"],
        ],
    )
    .await;
    assert_eq!(requests, 0, "a declared-capability provider was probed");
}

#[tokio::test(flavor = "multi_thread")]
async fn enabled_custom_provider_sends_inference_only_for_explicit_probes() {
    let mut provider = ProviderPreset::Custom.create("custom", "upstream-key");
    provider.enabled = true;
    provider.protocol = ProviderProtocol::AnthropicMessages;
    provider.api_path = "/v1/messages".to_owned();
    let (requests, _) = provider_commands(
        provider.clone(),
        &[
            &["catalog"],
            &["providers", "discover", "custom"],
            &["providers", "select", "custom", "--model", "manually-added"],
            &["catalog"],
        ],
    )
    .await;
    assert_eq!(requests, 0, "ordinary catalog operations sent inference");
    assert!(
        provider_commands(provider.clone(), &[&["providers", "probe", "custom"]])
            .await
            .0
            > 0
    );
    let (requests, outputs) = provider_commands(
        provider,
        &[&["probe-web-search", "--json"], &["models", "--json"]],
    )
    .await;
    assert!(requests > 0);
    let summary: serde_json::Value = serde_json::from_slice(&outputs[0]).unwrap();
    assert_eq!(summary["failed"], 1);
    let models: serde_json::Value = serde_json::from_slice(&outputs[1]).unwrap();
    assert_eq!(models[0]["id"], "old-model-custom");
    assert!(
        models[0].get("supports_web_search").is_none(),
        "a failed explicit probe is not a declaration of no support"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_probes_respect_all_selection_and_distinguish_tool_rejection() {
    let mut provider = ProviderPreset::Custom.create("custom", "fixture-key");
    provider.protocol = ProviderProtocol::AnthropicMessages;
    provider.model_selection = ModelSelectionMode::All;
    provider.api_path = "/unknown-400".into();
    let (requests, _) =
        provider_commands(provider.clone(), &[&["providers", "probe", "custom"]]).await;
    assert_eq!(requests, 1);
    for (path, unsupported) in [
        ("/unknown-400", false),
        ("/unknown-422", false),
        ("/unsupported-400", true),
    ] {
        provider.api_path = path.into();
        let (requests, outputs) = provider_commands(
            provider.clone(),
            &[&["probe-web-search", "--json"], &["models", "--json"]],
        )
        .await;
        assert_eq!(requests, 1, "a rejected request must not be retried");
        let result: serde_json::Value = serde_json::from_slice(&outputs[0]).unwrap();
        assert_eq!(result["unsupported"], u64::from(unsupported));
        let models: serde_json::Value = serde_json::from_slice(&outputs[1]).unwrap();
        assert_eq!(
            models[0]["supports_web_search"].as_bool(),
            unsupported.then_some(false)
        );
    }
}

#[tokio::test]
async fn native_protocols_are_not_negative_evidence_even_when_forced() {
    for (protocol, api_path) in [
        (ProviderProtocol::OpenAiResponses, "/v1/responses"),
        (ProviderProtocol::OpenAiChat, "/v1/chat/completions"),
    ] {
        let (address, requests) = spawn_paid_upstream().await;
        let dir = tempfile::tempdir().unwrap();
        let mut provider = ProviderPreset::Custom.create("native", "fixture-key");
        provider.base_url = format!("http://{address}");
        provider.protocol = protocol;
        provider.api_path = api_path.into();
        provider.cached_models = [("declared", Some(true)), ("unknown", None)]
            .map(|(id, flag)| ProviderModel {
                id: id.into(),
                supports_web_search: flag,
                ..Default::default()
            })
            .to_vec();
        provider.selected_models = vec!["declared".into(), "unknown".into()];
        // Simulate the negative rows saved by versions that treated a skipped
        // protocol as measured. Neither can override an actual declaration.
        let obsolete: serde_json::Map<_, _> = provider.selected_models.iter().map(|id| {
            let slug = format!("{id}-native");
            (slug.clone(), json!({"model":slug,"provider_id":"native","upstream_model":id,
             "supported":false,"evidence":"provider_protocol_has_no_anthropic_hosted_search","probed_at":1}))
        }).collect();
        let snapshot = json!({"version":4,"upstream":{"providers":[{"id":"native","enabled":true,
            "protocol":protocol,"base_url":provider.base_url,"api_path":api_path}],
            "web_search_tool_type":"web_search_20250305"},"models":obsolete});
        std::fs::write(
            dir.path().join("web-search-capabilities.json"),
            serde_json::to_vec(&snapshot).unwrap(),
        )
        .unwrap();
        save_stored_config_to_path(
            &dir.path().join("config.json"),
            &StoredGatewayConfig {
                providers: vec![provider],
                ..Default::default()
            },
        )
        .unwrap();
        for args in [
            &["models", "--json"][..],
            &["probe-web-search", "--force", "--json"][..],
            &["models", "--json"][..],
        ] {
            let out = common::tokio_cli(dir.path())
                .args(args)
                .output()
                .await
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            if args[0] == "models" {
                let models = data.as_array().unwrap();
                assert_eq!(
                    models
                        .iter()
                        .find(|m| m["id"] == "declared-native")
                        .unwrap()["supports_web_search"],
                    true
                );
                assert!(
                    models
                        .iter()
                        .find(|m| m["id"] == "unknown-native")
                        .unwrap()
                        .get("supports_web_search")
                        .is_none()
                );
            } else {
                assert_eq!(data["attempted"], 0);
                assert_eq!(data["unsupported"], 0);
            }
        }
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn decisive_custom_probe_beats_metadata_and_survives_inconclusive_retry() {
    for (path, measured) in [
        ("/unsupported-then-unknown", false),
        ("/positive-then-unknown", true),
    ] {
        let mut provider = ProviderPreset::Custom.create("custom", "fixture-key");
        provider.protocol = ProviderProtocol::AnthropicMessages;
        provider.api_path = path.into();
        provider.cached_models = vec![ProviderModel {
            id: "old-model".into(),
            supports_web_search: Some(!measured),
            ..Default::default()
        }];
        let (requests, outputs) = provider_commands(
            provider,
            &[
                &["models", "--json"],
                &["probe-web-search", "--force", "--json"],
                &["models", "--json"],
                &["probe-web-search", "--force", "--json"],
                &["models", "--json"],
                &["providers", "discover", "custom"],
                &["models", "--json"],
            ],
        )
        .await;
        let parsed: Vec<serde_json::Value> = outputs
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 5)
            .map(|(_, out)| serde_json::from_slice(out).unwrap())
            .collect();
        assert_eq!(requests, 2);
        assert_eq!(parsed[0][0]["supports_web_search"], !measured);
        assert_eq!(parsed[1]["attempted"], 1);
        assert_eq!(parsed[1]["supported"], u64::from(measured));
        assert_eq!(parsed[1]["unsupported"], u64::from(!measured));
        assert_eq!(parsed[2][0]["supports_web_search"], measured);
        assert_eq!(
            parsed[3]["failed"], 1,
            "the inconclusive attempt must be reported"
        );
        assert_eq!(
            parsed[4][0]["supports_web_search"], measured,
            "retain the previous verified result"
        );
        let refreshed = parsed[5]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "old-model-custom")
            .unwrap();
        assert_eq!(
            refreshed["supports_web_search"], measured,
            "metadata refresh must retain measured evidence for the same route"
        );
    }
}

#[tokio::test]
async fn explicit_all_without_cached_models_does_not_send_inference() {
    let (address, requests) = spawn_paid_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let mut provider = ProviderPreset::Custom.create("custom", "fixture-key");
    provider.base_url = format!("http://{address}");
    provider.model_selection = ModelSelectionMode::All;
    provider.cached_models.clear();
    provider.selected_models.clear();
    save_stored_config_to_path(
        &dir.path().join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();
    let output = common::tokio_cli(dir.path())
        .args(["--no-tui", "providers", "probe", "custom"])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no requested cached models to probe")
    );
    assert_eq!(requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn catalog_failures_and_changed_models_preserve_other_explicit_evidence() {
    use axum::http::{StatusCode, header};
    let requests = Arc::new(AtomicUsize::new(0));
    let refreshes = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/v1/models",
            get({
                let refreshes = refreshes.clone();
                move || {
                    let attempt = refreshes.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if attempt == 0 {
                            (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({})))
                        } else {
                            (StatusCode::OK, axum::Json(json!({"data":[{"id":"new"}]})))
                        }
                    }
                }
            }),
        )
        .route(
            "/v1/messages",
            post({
                let requests = requests.clone();
                move || {
                    requests.fetch_add(1, Ordering::SeqCst);
                    async {
                        (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            common::web_search_sse(),
                        )
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("official-models.json"), serde_json::to_vec(&json!({"models":[
        {"slug":"official-fixture","visibility":"list","context_window":100000,"max_context_window":200000}
    ]})).unwrap()).unwrap();
    let providers = ["saved", "changing"].map(|id| {
        let mut p = ProviderPreset::Custom.create(id, "fixture-key");
        p.base_url = base.clone();
        p.api_path = "/v1/messages".into();
        p.protocol = ProviderProtocol::AnthropicMessages;
        p.quota_url = Some(format!("{base}/quota"));
        p.models_refreshed_at_ms = Some(1);
        p.cached_models = vec![ProviderModel {
            id: "same".into(),
            ..Default::default()
        }];
        p.selected_models = vec!["same".into()];
        p
    });
    save_stored_config_to_path(
        &dir.path().join("config.json"),
        &StoredGatewayConfig {
            providers: providers.to_vec(),
            official_selected_models: Some(vec!["official-fixture".into()]),
            ..Default::default()
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let mut cmd = common::tokio_cli(dir.path());
        cmd.arg("--no-tui").args(args);
        async move { cmd.output().await.unwrap() }
    };
    let explicit = run(&["probe-web-search", "--json"]).await;
    assert!(
        explicit.status.success(),
        "{}",
        String::from_utf8_lossy(&explicit.stderr)
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    for (args, success) in [
        (
            &["providers", "select", "saved", "--model", "same"][..],
            true,
        ),
        (
            &[
                "providers",
                "select",
                "official",
                "--model",
                "official-fixture",
            ][..],
            true,
        ),
        (
            &["providers", "select", "official", "--model-order=family"][..],
            true,
        ),
        (
            &[
                "providers",
                "select",
                "official",
                "--model-context",
                "official-fixture=120000",
            ][..],
            true,
        ),
        (&["providers", "discover", "changing"][..], false),
        (&["providers", "discover", "changing"][..], true),
    ] {
        let output = run(args).await;
        assert_eq!(
            output.status.success(),
            success,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = run(&["models", "--json"]).await;
        assert!(output.status.success());
        let models: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            models.iter().find(|m| m["id"] == "same-saved").unwrap()["supports_web_search"],
            true
        );
    }
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "refresh or reselection sent inference"
    );
    let cached = run(&["probe-web-search", "--json"]).await;
    let report: serde_json::Value = serde_json::from_slice(&cached.stdout).unwrap();
    assert_eq!(
        report["attempted"], 1,
        "only the newly discovered model is unknown"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    assert!(
        !report["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["model"] == "same-changing")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_provider_models_are_never_probed_automatically() {
    let (address, completions) = spawn_paid_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("gateway.json");
    let mut provider = ProviderPreset::Custom.create("openrouter", "upstream-key");
    provider.base_url = format!("http://{address}");
    provider.enabled = false;
    provider.models_refreshed_at_ms = Some(1);
    provider.cached_models = vec![ProviderModel {
        id: "old-model".to_owned(),
        ..ProviderModel::default()
    }];
    provider.selected_models = vec!["old-model".to_owned()];
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            config_version: CONFIG_VERSION,
            providers: vec![provider],
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();

    for args in [
        &["providers", "discover", "openrouter"][..],
        &[
            "providers",
            "select",
            "openrouter",
            "--model",
            "new-expensive-model",
        ][..],
    ] {
        let mut command = common::cli(directory.path());
        command
            .arg("--no-tui")
            .args(args.iter())
            .env("CODEX_GATEWAY_CONFIG", &config_path);
        let output = tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    assert_eq!(
        completions.load(Ordering::SeqCst),
        0,
        "a disabled provider received paid completion requests"
    );
}

fn sse_lines(events: &[serde_json::Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn message_start_event() -> serde_json::Value {
    json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"fixture","stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}})
}

#[tokio::test(flavor = "multi_thread")]
async fn catalog_unknown_baidu_models_are_probeable_explicitly_but_declared_ones_stay_unprobed() {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    use std::sync::Mutex;

    let requested = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&requested);
    let app = Router::new()
        .route(
            "/openapi/v2/available_models",
            post(|| async {
                axum::Json(json!({
                    "success": true,
                    "data": [
                        {"model":"declared-yes","price_type":"normal","capability_set":["web_search"],
                         "capability":{"supports_image":false,"context_window":128000,"ratio":"1.0","model_description":"declared"}},
                        {"model":"unknown-ok","price_type":"normal","capability_set":[],
                         "capability":{"supports_image":false,"context_window":128000,"ratio":"1.0","model_description":"unknown ok"}},
                        {"model":"unknown-no","price_type":"normal","capability_set":[],
                         "capability":{"supports_image":false,"context_window":128000,"ratio":"1.0","model_description":"unknown no"}}
                    ]
                }))
            }),
        )
        .route(
            "/v1/messages",
            post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let seen = Arc::clone(&seen);
                async move {
                    let model = body["model"].as_str().unwrap_or("").to_owned();
                    seen.lock().unwrap().push(model.clone());
                    match model.as_str() {
                        "unknown-ok" => (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            common::web_search_sse(),
                        )
                            .into_response(),
                        "unknown-no" => (
                            StatusCode::BAD_REQUEST,
                            axum::Json(
                                json!({"error":{"code":"unsupported_tool","param":"tools[0].type"}}),
                            ),
                        )
                            .into_response(),
                        _ => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("unexpected probe for {model}"),
                        )
                            .into_response(),
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut provider = ProviderPreset::BaiduOneApi.create("baidu-oneapi", "fixture-key");
    provider.quota_username = Some("fixture-user".to_owned());
    provider.base_url = format!("http://{address}");
    provider.api_path = "/v1/messages".to_owned();
    provider.protocol = ProviderProtocol::AnthropicMessages;
    provider.models_refreshed_at_ms = Some(1);
    provider.cached_models = [
        ("declared-yes", Some(true)),
        ("unknown-ok", None),
        ("unknown-no", None),
    ]
    .into_iter()
    .map(|(id, flag)| ProviderModel {
        id: id.into(),
        supports_web_search: flag,
        context_window: Some(128000),
        ..Default::default()
    })
    .collect();
    provider.selected_models = vec![
        "declared-yes".into(),
        "unknown-ok".into(),
        "unknown-no".into(),
    ];
    let config_path = root.join("config.json");
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            config_version: CONFIG_VERSION,
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();
    let metadata_path = root.join("metadata.json");
    std::fs::write(&metadata_path, b"{}").unwrap();

    let run = |args: &[&str]| {
        let mut cmd = common::tokio_cli(root);
        cmd.arg("--no-tui")
            .args(args)
            .env("CODEX_GATEWAY_CONFIG", &config_path)
            .env("CODEX_GATEWAY_MODEL_METADATA", &metadata_path);
        async move { cmd.output().await.unwrap() }
    };

    // Ordinary catalog reads never send inference.
    let out = run(&["models", "--json"]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(requested.lock().unwrap().is_empty());

    // Explicit probe decides each unknown model; catalog-declared model is skipped.
    let out = run(&["probe-web-search", "--json"]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    {
        let seen = requested.lock().unwrap();
        assert_eq!(
            summary["attempted"],
            json!(2),
            "only the two catalog-unknown models may be attempted: {summary}"
        );
        let result_for = |slug: &str| {
            summary["results"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["model"] == json!(slug))
                .unwrap_or_else(|| panic!("missing {slug} in {summary}"))
                .clone()
        };
        assert_eq!(
            result_for("unknown-ok-baidu-oneapi")["supported"],
            json!(true),
            "unknown-ok must be measured as supported: {summary}"
        );
        assert_eq!(
            result_for("unknown-no-baidu-oneapi")["supported"],
            json!(false),
            "unknown-no must be measured as unsupported: {summary}"
        );
        assert_eq!(
            result_for("declared-yes-baidu-oneapi")["supported"],
            json!(true)
        );
        assert_eq!(seen.len(), 2, "declared-yes must never be probed: {seen:?}");
        assert!(seen.iter().all(|m| m != "declared-yes"), "{seen:?}");
    }

    let out = run(&["models", "--json"]).await;
    let models: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    let flag_of = |id: &str| {
        models
            .iter()
            .find(|m| m["id"] == json!(format!("{id}-baidu-oneapi")))
            .unwrap_or_else(|| panic!("missing {id} in {models:?}"))["supports_web_search"]
            .clone()
    };
    assert_eq!(flag_of("declared-yes"), json!(true));
    assert_eq!(flag_of("unknown-ok"), json!(true));
    assert_eq!(flag_of("unknown-no"), json!(false));

    // A second non-forced explicit run reuses cached probe results.
    requested.lock().unwrap().clear();
    let out = run(&["probe-web-search", "--json"]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        summary["attempted"],
        json!(0),
        "cached probe results must be reused: {summary}"
    );
    assert!(requested.lock().unwrap().is_empty());

    // --force still never probes a catalog-declared boolean, only unknown models.
    requested.lock().unwrap().clear();
    let out = run(&["probe-web-search", "--force", "--json"]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    {
        let seen = requested.lock().unwrap();
        assert_eq!(
            seen.len(),
            2,
            "forced probe must not hit declared-yes: {seen:?}"
        );
        assert!(seen.iter().all(|m| m != "declared-yes"), "{seen:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_probe_matches_mapper_for_idless_skips_and_interleaved_searches() {
    use axum::http::header;
    use axum::response::IntoResponse;

    let app = Router::new().route(
        "/v1/messages",
        post(|axum::Json(body): axum::Json<serde_json::Value>| async move {
            let model = body["model"].as_str().unwrap_or("");
            let events = match model {
                "idless-skip-then-real" => {
                    let mut ev = vec![
                        message_start_event(),
                        // Aborted empty search omitting id (Baidu OneAPI Kimi shape).
                        json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","name":"web_search","input":{}}}),
                        json!({"type":"content_block_stop","index":0}),
                        // Exact empty result without tool_use_id retires the skipped search.
                        json!({"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","content":[]}}),
                        json!({"type":"content_block_stop","index":1}),
                    ];
                    ev.extend([
                        json!({"type":"content_block_start","index":2,"content_block":{"type":"server_tool_use","id":"srv_real_1","name":"web_search","input":{}}}),
                        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"codex release\"}"}}),
                        json!({"type":"content_block_stop","index":2}),
                        json!({"type":"content_block_start","index":3,"content_block":{"type":"web_search_tool_result","tool_use_id":"srv_real_1","content":[{"type":"web_search_result","title":"Codex","url":"https://openai.com/codex"}]}}),
                        json!({"type":"content_block_stop","index":3}),
                        json!({"type":"message_stop"}),
                    ]);
                    ev
                }
                "interleaved-two-searches" => vec![
                    message_start_event(),
                    json!({"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use","id":"srv_a","name":"web_search","input":{"query":"q1"}}}),
                    json!({"type":"content_block_stop","index":1}),
                    json!({"type":"content_block_start","index":2,"content_block":{"type":"server_tool_use","id":"srv_b","name":"web_search","input":{"query":"q2"}}}),
                    json!({"type":"content_block_stop","index":2}),
                    json!({"type":"content_block_start","index":3,"content_block":{"type":"web_search_tool_result","tool_use_id":"srv_b","content":[{"type":"web_search_result","title":"B","url":"https://example.com/b"}]}}),
                    json!({"type":"content_block_stop","index":3}),
                    json!({"type":"content_block_start","index":4,"content_block":{"type":"web_search_tool_result","tool_use_id":"srv_a","content":[{"type":"web_search_result","title":"A","url":"https://example.com/a"}]}}),
                    json!({"type":"content_block_stop","index":4}),
                    json!({"type":"message_stop"}),
                ],
                _ => vec![
                    message_start_event(),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","name":"web_search","input":{}}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","content":[]}}),
                    json!({"type":"content_block_stop","index":1}),
                    json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":"no search needed"}}),
                    json!({"type":"content_block_stop","index":2}),
                    json!({"type":"message_stop"}),
                ],
            };
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                sse_lines(&events),
            )
                .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut provider = ProviderPreset::Custom.create("custom", "fixture-key");
    provider.protocol = ProviderProtocol::AnthropicMessages;
    provider.api_path = "/v1/messages".into();
    provider.base_url = format!("http://{address}");
    provider.cached_models = [
        "idless-skip-then-real",
        "interleaved-two-searches",
        "only-skipped-empty",
    ]
    .into_iter()
    .map(|id| ProviderModel {
        id: id.into(),
        supports_web_search: None,
        ..Default::default()
    })
    .collect();
    provider.selected_models = provider
        .cached_models
        .iter()
        .map(|m| m.id.clone())
        .collect();
    let config_path = root.join("config.json");
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            config_version: CONFIG_VERSION,
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();

    let mut probe = common::tokio_cli(root);
    probe
        .arg("--no-tui")
        .args(["probe-web-search", "--force", "--json"])
        .env("CODEX_GATEWAY_CONFIG", &config_path);
    let out = probe.output().await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();

    let mut ls = common::tokio_cli(root);
    ls.arg("--no-tui")
        .args(["models", "--json"])
        .env("CODEX_GATEWAY_CONFIG", &config_path);
    let out = ls.output().await.unwrap();
    assert!(out.status.success());
    let models: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    let flag_of = |id: &str| {
        models
            .iter()
            .find(|m| m["id"] == json!(format!("{id}-custom")))
            .unwrap()["supports_web_search"]
            .clone()
    };
    assert_eq!(
        flag_of("idless-skip-then-real"),
        json!(true),
        "mapper skips the id-less aborted empty search and completes the real search: {summary}"
    );
    assert_eq!(
        flag_of("interleaved-two-searches"),
        json!(true),
        "both interleaved searches complete in mapper output: {summary}"
    );
    assert_ne!(
        flag_of("only-skipped-empty"),
        json!(true),
        "a skipped empty search with no completed web_search_call is not positive evidence: {summary}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn kiro_native_protocol_is_never_probed_by_web_search_probe() {
    use axum::http::StatusCode;

    let posts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&posts);
    let app = Router::new().fallback(post(move || {
        let counted = Arc::clone(&counted);
        async move {
            counted.fetch_add(1, Ordering::SeqCst);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "kiro expects native protocol",
            )
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut provider = ProviderPreset::Kiro.create("kiro", "fixture-key");
    provider.base_url = format!("http://{address}");
    provider.api_path = "/".to_owned();
    provider.models_refreshed_at_ms = Some(1);
    provider.cached_models = vec![ProviderModel {
        id: "kiro-model".to_owned(),
        supports_web_search: None,
        ..Default::default()
    }];
    provider.selected_models = vec!["kiro-model".to_owned()];
    let config_path = root.join("config.json");
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            config_version: CONFIG_VERSION,
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();

    for args in [
        &["probe-web-search", "--json"][..],
        &["probe-web-search", "--force", "--json"][..],
    ] {
        let mut cmd = common::tokio_cli(root);
        cmd.arg("--no-tui")
            .args(args)
            .env("CODEX_GATEWAY_CONFIG", &config_path);
        let out = cmd.output().await.unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            summary["attempted"],
            json!(0),
            "Kiro's logical Anthropic protocol runs over Kiro's native adapter, not Messages HTTP: {summary}"
        );
        assert_eq!(
            posts.load(Ordering::SeqCst),
            0,
            "no probe request may reach a Kiro native upstream"
        );
    }
}
