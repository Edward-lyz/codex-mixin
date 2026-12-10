//! Managing providers and reading catalogs do not authorize paid inference.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::routing::{get, post};
use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::{
    CONFIG_VERSION, ProviderDefinition, ProviderModel, ProviderPreset, ProviderProtocol,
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
        .fallback(post(move || {
            let counted = Arc::clone(&counted);
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                (axum::http::StatusCode::PAYMENT_REQUIRED, "billed")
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
