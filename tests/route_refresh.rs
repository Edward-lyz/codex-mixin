//! Provider model refreshes must keep the new catalog even when a saved route
//! references a model that disappeared upstream. Unusable routes are disabled
//! with their configuration intact; failover can use any remaining member.

use std::net::SocketAddr;
use std::path::Path;
use std::process::Output;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::routing::get;
use codex_mixin::config::{
    CriticToolsConfig, FailoverRoute, FusionMode, FusionProfile, StoredGatewayConfig,
    load_stored_config_from_path, save_stored_config_to_path,
};
use codex_mixin::provider::{ProviderModel, ProviderPreset};
use serde_json::{Value, json};

#[path = "route_refresh/authoring.rs"]
mod authoring;
mod common;

const ROUTE: &str = "auto/panel-route";
const MISSING_MODEL: &str = "removed-openrouter";

#[tokio::test(flavor = "multi_thread")]
async fn refresh_disables_routes_with_removed_models_and_preserves_configuration() {
    let models = Arc::new(Mutex::new(vec![
        "panel".to_owned(),
        "judge".to_owned(),
        "final".to_owned(),
    ]));
    let address = spawn_models_upstream(Arc::clone(&models)).await;
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("gateway.json");
    let mut provider = ProviderPreset::OpenRouter.create("openrouter", "upstream-key");
    provider.base_url = format!("http://{address}");
    provider.models_refreshed_at_ms = Some(1);
    provider.cached_models = provider_models(&["panel", "removed", "judge", "final"]);
    provider.selected_models = ["panel", "removed", "judge", "final"]
        .map(str::to_owned)
        .to_vec();
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            providers: vec![provider],
            fusion_profiles: vec![fusion_profile()],
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();

    let discover = run_cli(
        directory.path(),
        &config_path,
        &["--no-tui", "providers", "discover", "openrouter"],
    )
    .await;
    assert!(
        discover.status.success(),
        "{}",
        String::from_utf8_lossy(&discover.stderr)
    );

    let stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
    assert_eq!(stored.disabled_routes, vec![ROUTE.to_owned()]);
    assert!(
        stored.providers[0]
            .cached_models
            .iter()
            .all(|model| model.id != "removed")
    );
    assert_eq!(
        stored.fusion_profiles[0].critic_models,
        vec!["panel-openrouter".to_owned(), MISSING_MODEL.to_owned(),]
    );

    let list = run_cli(
        directory.path(),
        &config_path,
        &["--no-tui", "providers", "list"],
    )
    .await;
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(
        stdout.contains("model route auto/panel-route is disabled"),
        "{stdout}"
    );
    assert!(stdout.contains(MISSING_MODEL), "{stdout}");

    let providers = run_cli(
        directory.path(),
        &config_path,
        &["--no-tui", "providers", "list", "--json"],
    )
    .await;
    assert!(providers.status.success());
    let providers: Value = serde_json::from_slice(&providers.stdout).unwrap();
    assert_eq!(providers["route_warnings"][0]["model"], ROUTE);
    assert_eq!(providers["route_warnings"][0]["enabled"], false);
    assert_eq!(
        providers["route_warnings"][0]["missing_models"][0],
        MISSING_MODEL
    );

    let routes = run_cli(
        directory.path(),
        &config_path,
        &["--no-tui", "route", "list", "--json"],
    )
    .await;
    assert!(routes.status.success());
    let routes: Value = serde_json::from_slice(&routes.stdout).unwrap();
    assert_eq!(routes["routes"][0]["enabled"], false);
    assert_eq!(routes["routes"][0]["missing_models"][0], MISSING_MODEL);

    let doctor = run_cli(
        directory.path(),
        &config_path,
        &["--no-tui", "doctor", "--quick", "--json"],
    )
    .await;
    assert!(doctor.status.success());
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let route_check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "model_routes")
        .unwrap();
    assert_eq!(route_check["status"], "warning");
    assert!(
        route_check["detail"]
            .as_str()
            .unwrap()
            .contains(MISSING_MODEL)
    );

    let still_missing = run_cli(
        directory.path(),
        &config_path,
        &["--no-tui", "route", "enable", "--model", ROUTE],
    )
    .await;
    assert!(!still_missing.status.success());

    models.lock().unwrap().push("removed".to_owned());
    let discover = run_cli(
        directory.path(),
        &config_path,
        &["--no-tui", "providers", "discover", "openrouter"],
    )
    .await;
    assert!(
        discover.status.success(),
        "{}",
        String::from_utf8_lossy(&discover.stderr)
    );

    let enable = run_cli(
        directory.path(),
        &config_path,
        &["--no-tui", "route", "enable", "--model", ROUTE],
    )
    .await;
    assert!(
        enable.status.success(),
        "{}",
        String::from_utf8_lossy(&enable.stderr)
    );
    let stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
    assert!(stored.disabled_routes.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_keeps_failover_enabled_until_no_members_remain() {
    let models = Arc::new(Mutex::new(vec![
        "fallback".to_owned(),
        "unrelated".to_owned(),
    ]));
    let address = spawn_models_upstream(Arc::clone(&models)).await;
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("gateway.json");
    let mut provider = ProviderPreset::OpenRouter.create("openrouter", "upstream-key");
    provider.base_url = format!("http://{address}");
    provider.models_refreshed_at_ms = Some(1);
    provider.cached_models = provider_models(&["source", "fallback", "unrelated"]);
    provider.selected_models = ["source", "fallback", "unrelated"]
        .map(str::to_owned)
        .to_vec();
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            providers: vec![provider],
            failover_routes: vec![FailoverRoute {
                id: Some("failover-route".to_owned()),
                source: "source-openrouter".to_owned(),
                fallbacks: vec!["fallback-openrouter".to_owned()],
            }],
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();

    let discover = run_cli(
        directory.path(),
        &config_path,
        &["--no-tui", "providers", "discover", "openrouter"],
    )
    .await;
    assert!(
        discover.status.success(),
        "{}",
        String::from_utf8_lossy(&discover.stderr)
    );

    let stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
    assert!(stored.disabled_routes.is_empty());
    assert_eq!(stored.failover_routes[0].source, "source-openrouter");
    assert_eq!(stored.failover_routes[0].fallbacks, ["fallback-openrouter"]);

    let routes = run_cli(
        directory.path(),
        &config_path,
        &["--no-tui", "route", "list", "--json"],
    )
    .await;
    assert!(routes.status.success());
    let routes: Value = serde_json::from_slice(&routes.stdout).unwrap();
    assert_eq!(routes["routes"][0]["enabled"], true);
    assert_eq!(
        routes["routes"][0]["missing_models"],
        json!(["source-openrouter"])
    );

    models.lock().unwrap().retain(|model| model != "fallback");
    let discover = run_cli(
        directory.path(),
        &config_path,
        &["--no-tui", "providers", "discover", "openrouter"],
    )
    .await;
    assert!(
        discover.status.success(),
        "{}",
        String::from_utf8_lossy(&discover.stderr)
    );
    let stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
    assert_eq!(stored.disabled_routes, ["auto/failover-route"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_distinguishes_unbound_official_fallback_from_unwarmed_binding() {
    use codex_mixin::provider::{OAuthCredentialSource, ProviderOAuthBinding};
    for bound in [false, true] {
        let models = Arc::new(Mutex::new(vec!["unrelated".to_owned()]));
        let address = spawn_models_upstream(models).await;
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("gateway.json");
        let mut provider = ProviderPreset::OpenRouter.create("openrouter", "fixture-key");
        provider.base_url = format!("http://{address}");
        provider.models_refreshed_at_ms = Some(1);
        provider.cached_models = provider_models(&["source"]);
        provider.selected_models = vec!["source".to_owned()];
        let mut providers = vec![provider];
        if bound {
            let mut official = ProviderPreset::OpenAi.create("openai", "");
            official.oauth = Some(ProviderOAuthBinding::new(
                OAuthCredentialSource::Main,
                Some("fixture-account".to_owned()),
            ));
            official.model_selection = codex_mixin::provider::ModelSelectionMode::All;
            official.cached_models.clear();
            providers.push(official);
        }
        save_stored_config_to_path(
            &config_path,
            &StoredGatewayConfig {
                providers,
                default_openai_account: bound
                    .then(|| codex_mixin::provider::DefaultOpenAiAccount::new("openai")),
                failover_routes: vec![FailoverRoute {
                    id: Some("official-backup".to_owned()),
                    source: "source-openrouter".to_owned(),
                    fallbacks: vec!["official:gpt-fixture".to_owned()],
                }],
                ..StoredGatewayConfig::default()
            },
        )
        .unwrap();
        let routes = run_cli(
            directory.path(),
            &config_path,
            &["--no-tui", "route", "list", "--json"],
        )
        .await;
        assert!(
            routes.status.success(),
            "{}",
            String::from_utf8_lossy(&routes.stderr)
        );
        let routes: Value = serde_json::from_slice(&routes.stdout).unwrap();
        assert_eq!(
            routes["routes"][0]["missing_models"],
            if bound {
                Value::Null
            } else {
                json!(["official:gpt-fixture"])
            }
        );
        let discover = run_cli(
            directory.path(),
            &config_path,
            &["--no-tui", "providers", "discover", "openrouter"],
        )
        .await;
        assert!(
            discover.status.success(),
            "{}",
            String::from_utf8_lossy(&discover.stderr)
        );
        let config = load_stored_config_from_path(&config_path).unwrap().unwrap();
        assert_eq!(
            config
                .disabled_routes
                .contains(&"auto/official-backup".to_owned()),
            !bound
        );
    }
}

#[test]
fn quick_doctor_distinguishes_all_partial_and_empty_model_selections() {
    use codex_mixin::provider::{ModelSelectionMode, ProviderModelSource};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let mut all = ProviderPreset::Custom.create("east", "fixture");
    all.base_url = "http://127.0.0.1:9".to_owned();
    all.model_selection = ModelSelectionMode::All;
    all.selected_models.clear();
    all.cached_models = provider_models(&["chat", "other"]);
    let mut partial = all.clone();
    partial.id = "west".to_owned();
    partial.model_selection = ModelSelectionMode::Selected;
    partial.selected_models = vec!["chat".to_owned(), "retired".to_owned()];
    let mut fixed = partial.clone();
    fixed.id = "static".to_owned();
    fixed.model_source = ProviderModelSource::Static;
    let mut empty = fixed.clone();
    fixed.models_refresh_error = Some("refresh failed for fixture".to_owned());
    let mut unavailable = partial.clone();
    unavailable.id = "retired-only".to_owned();
    unavailable.selected_models = vec!["retired".to_owned()];
    unavailable.models_refresh_error = Some("catalog timeout for fixture".to_owned());
    empty.id = "empty".to_owned();
    empty.selected_models.clear();
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: vec![all, partial, fixed, unavailable, empty],
            ..Default::default()
        },
    )
    .unwrap();

    let output = common::cli(root)
        .args(["--no-tui", "doctor", "--quick", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let providers = report["providers"].as_array().unwrap();
    let row = |id: &str| {
        providers
            .iter()
            .find(|item| item["provider_id"] == id)
            .unwrap()
    };
    assert_eq!(row("east")["status"], "ok");
    assert_eq!(row("east")["selected_model_count"], 2);
    assert_eq!(row("east")["routable_model_count"], 2);
    for id in ["west", "static"] {
        let check = row(id);
        assert_eq!(check["status"], "warning", "{check}");
        assert_eq!(check["selected_model_count"], 2);
        assert_eq!(check["routable_model_count"], 1);
        assert!(
            check["detail"]
                .as_str()
                .unwrap()
                .contains("unavailable_selected_models")
        );
    }
    let refresh = row("static")["detail"].as_str().unwrap();
    assert!(refresh.contains("refresh failed") && !refresh.contains("fixture"));
    let missing = row("retired-only");
    assert_eq!(missing["status"], "error");
    assert_eq!(missing["selected_model_count"], 1);
    assert_eq!(missing["routable_model_count"], 0);
    let detail = missing["detail"].as_str().unwrap();
    assert!(detail.contains("unavailable_selected_models"));
    assert!(detail.contains("provider list --json"));
    assert!(detail.contains("catalog timeout") && !detail.contains("fixture"));
    assert_eq!(row("empty")["status"], "error");
    assert!(
        row("empty")["message"]
            .as_str()
            .unwrap()
            .contains("provider select empty")
    );
    assert!(
        providers
            .iter()
            .all(|item| item["paid_inference_performed"] == false)
    );
}

fn fusion_profile() -> FusionProfile {
    FusionProfile {
        id: "panel-route".to_owned(),
        mode: FusionMode::Orchestration,
        effort: Default::default(),
        fast_model: None,
        time_routes: Vec::new(),
        critic_models: vec!["panel-openrouter".to_owned(), MISSING_MODEL.to_owned()],
        judge_model: "judge-openrouter".to_owned(),
        final_model: "final-openrouter".to_owned(),
        policy: None,
        min_successful: 1,
        max_completion_tokens: 1024,
        timeout_ms: 10_000,
        show_intermediate_results: false,
        critic_tools: CriticToolsConfig::default(),
    }
}

fn provider_models(ids: &[&str]) -> Vec<ProviderModel> {
    ids.iter()
        .map(|id| ProviderModel {
            id: (*id).to_owned(),
            ..ProviderModel::default()
        })
        .collect()
}

async fn run_cli(directory: &Path, config_path: &Path, args: &[&str]) -> Output {
    let directory = directory.to_path_buf();
    let config_path = config_path.to_path_buf();
    let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || {
        common::cli(&directory)
            .args(args)
            .env("CODEX_GATEWAY_CONFIG", config_path)
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

async fn spawn_models_upstream(models: Arc<Mutex<Vec<String>>>) -> SocketAddr {
    let app = Router::new().route(
        "/v1/models",
        get(move || {
            let models = Arc::clone(&models);
            async move {
                let data = models
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|id| json!({"id": id}))
                    .collect::<Vec<_>>();
                axum::Json(json!({"object": "list", "data": data}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    address
}
