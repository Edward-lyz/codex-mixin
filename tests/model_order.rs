mod common;

use std::fs;
use std::path::Path;

use codex_mixin::clients::codex;
use codex_mixin::config::{
    StoredGatewayConfig, load_stored_config_from_path, save_stored_config_to_path,
};
use codex_mixin::provider::{ModelOrder, ProviderModel, ProviderModelSource, ProviderPreset};
use serde_json::{Value, json};

fn prepare(root: &Path, official: bool) -> std::path::PathBuf {
    let home = root.join("codex");
    fs::create_dir_all(&home).unwrap();
    let catalog = home.join("models.json");
    fs::write(&catalog, "{\"models\":[]}").unwrap();
    let mut document = toml_edit::DocumentMut::new();
    codex::upsert(
        &mut document,
        None,
        &catalog,
        "http://127.0.0.1:9/v1",
        "text",
        Some("fixture-client-key"),
        official,
    )
    .unwrap();
    fs::write(home.join("config.toml"), codex::serialize(&document)).unwrap();
    let mut provider = ProviderPreset::Custom.create("test", "fixture-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = [
        "Claude Haiku 5.5",
        "Opus 4.8",
        "Opus 5.5",
        "Claude Sonnet 5.5",
    ]
    .map(str::to_owned)
    .to_vec();
    provider.cached_models = provider
        .selected_models
        .iter()
        .map(|id| ProviderModel {
            id: id.clone(),
            supports_function_tools: Some(true),
            ..Default::default()
        })
        .collect();
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();
    catalog
}

fn select(root: &Path, id: &str, args: &[&str]) -> std::process::Output {
    common::cli(root)
        .args(["--no-tui", "--json-errors", "providers", "select", id])
        .args(args)
        .env(
            "CODEX_GATEWAY_MODEL_METADATA_URL",
            "http://127.0.0.1:9/models.json",
        )
        .output()
        .unwrap()
}

fn catalog_models(path: &Path) -> Vec<Value> {
    serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap()["models"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn cli_model_order_is_persisted_and_reaches_codex_priorities() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let catalog = prepare(root, false);
    for (mode, expected) in [
        (
            "manual",
            [
                "Claude Haiku 5.5",
                "Opus 4.8",
                "Opus 5.5",
                "Claude Sonnet 5.5",
            ],
        ),
        (
            "family",
            [
                "Opus 5.5",
                "Claude Sonnet 5.5",
                "Claude Haiku 5.5",
                "Opus 4.8",
            ],
        ),
    ] {
        let mut args = vec!["--model-order", mode];
        if mode == "manual" {
            for model in expected {
                args.extend(["--model", model]);
            }
        }
        let output = select(root, "test", &args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let config = load_stored_config_from_path(&root.join("config.json"))
            .unwrap()
            .unwrap();
        assert_eq!(config.providers[0].model_order.as_str(), mode);
        assert_eq!(config.providers[0].selected_models, expected);
        let models = catalog_models(&catalog);
        assert_eq!(
            models
                .iter()
                .map(|model| model["slug"].as_str().unwrap())
                .collect::<Vec<_>>(),
            expected.map(|id| format!("{id}-test"))
        );
        assert!(
            models
                .windows(2)
                .all(|pair| pair[0]["priority"].as_u64() < pair[1]["priority"].as_u64())
        );
    }
    let output = select(
        root,
        "test",
        &["--model", "Opus 4.8", "--model", "Claude Haiku 5.5"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config = load_stored_config_from_path(&root.join("config.json"))
        .unwrap()
        .unwrap();
    assert_eq!(config.providers[0].model_order, ModelOrder::Manual);
    assert_eq!(
        config.providers[0].selected_models,
        ["Opus 4.8", "Claude Haiku 5.5"]
    );
    assert_eq!(catalog_models(&catalog)[0]["slug"], "Opus 4.8-test");
}

#[test]
fn explicit_selection_and_context_updates_preserve_requested_order_mode() {
    for (mode, expected) in [
        ("manual", ["Opus 4.8", "Claude Haiku 5.5"]),
        ("family", ["Claude Haiku 5.5", "Opus 4.8"]),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let catalog = prepare(root, false);
        let output = select(
            root,
            "test",
            &[
                "--model-order",
                mode,
                "--model",
                "Opus 4.8",
                "--model",
                "Claude Haiku 5.5",
            ],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        for arguments in [
            ["--model-context", "Opus 4.8=64000"],
            ["--clear-model-context", "Opus 4.8"],
        ] {
            let output = select(root, "test", &arguments);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let config = load_stored_config_from_path(&root.join("config.json"))
                .unwrap()
                .unwrap();
            assert_eq!(config.providers[0].model_order.as_str(), mode);
            assert_eq!(config.providers[0].selected_models, expected);
            let models = catalog_models(&catalog);
            assert_eq!(models[0]["slug"], format!("{}-test", expected[0]));
            assert_eq!(models[1]["slug"], format!("{}-test", expected[1]));
        }
    }
}

#[test]
fn custom_gpt_inherits_only_its_own_persistent_budget_on_sync() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let catalog = prepare(root, true);
    let path = root.join("config.json");
    let mut config = load_stored_config_from_path(&path).unwrap().unwrap();
    let provider = &mut config.providers[0];
    provider.selected_models = vec!["gpt-6.3-astra".into(), "gpt-6.3-astra-other".into()];
    provider.cached_models = provider
        .selected_models
        .iter()
        .map(|id| ProviderModel {
            id: id.clone(),
            supports_thinking: Some(true),
            supports_function_tools: Some(true),
            ..Default::default()
        })
        .collect();
    save_stored_config_to_path(&path, &config).unwrap();
    let level = json!({"effort":"persistent","description":"Keep working"});
    let budget = json!({"budget_seconds":86400,"refresh_interval_seconds":43200,
        "instructions":"Keep working", "deadline_template":"Deadline: {deadline}"});
    let template = root.join("official-template.json");
    let mut official = json!({"models":[
        {"slug":"gpt-6.3-astra", "supported_reasoning_levels":[level],
         "model_messages":{"instructions_template":"native", "persistent_turn_budget":budget}},
        {"slug":"gpt-5.4-mini", "model_messages":{"instructions_template":"generic"}}
    ]});
    for enabled in [true, false] {
        if !enabled {
            official["models"][0]["supported_reasoning_levels"] = json!([]);
        }
        fs::write(&template, serde_json::to_vec(&official).unwrap()).unwrap();
        let output = select(root, "test", &["--model-order=family"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let models = catalog_models(&catalog);
        for slug in ["gpt-6.3-astra-test", "gpt-6.3-astra-other-test"] {
            let model = models.iter().find(|m| m["slug"] == slug).unwrap();
            let levels = model["supported_reasoning_levels"].as_array().unwrap();
            let expected = enabled && slug == "gpt-6.3-astra-test";
            assert_eq!(levels.contains(&level), expected, "{slug}");
            assert!(levels.iter().any(|l| l["effort"] == "ultra"));
            let messages = &model["model_messages"];
            assert_eq!(messages["instructions_template"], "generic");
            assert_eq!(
                messages.get("persistent_turn_budget"),
                expected.then_some(&budget)
            );
        }
    }
}

#[test]
fn account_catalog_membership_and_manual_order_reach_codex_together() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let catalog = prepare(root, true);
    fs::write(
        root.join("codex/auth.json"),
        serde_json::to_vec(&json!({"tokens":{
            "access_token":"fixture-token","account_id":"fixture-account"
        }}))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        root.join("official-template.json"),
        serde_json::to_vec(&json!({"models":[
            {"slug":"gpt-5.5","visibility":"list"},
            {"slug":"gpt-current","visibility":"list","context_window":272000,
                "max_context_window":872000,"auto_compact_token_limit":200000,
                "base_instructions":"public instructions"},
            {"slug":"gpt-hidden","visibility":"list"}
        ]}))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        root.join("official-models.json"),
        serde_json::to_vec(&json!({
            "codex_mixin_source":"https://chatgpt.com/backend-api/codex/models",
            "codex_mixin_account_id":"fixture-account",
            "models":[
                {"slug":"gpt-current","visibility":"list","context_window":500000,
                    "max_context_window":1000000,"auto_compact_token_limit":450000},
                {"slug":"gpt-hidden","visibility":"hide"},
                {"slug":"gpt-new","visibility":"list","context_window":600000}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let output = select(root, "test", &["--model-order=family"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let models = catalog_models(&catalog);
    assert!(models.iter().any(|model| model["slug"] == "gpt-5.5"));
    assert_eq!(
        models
            .iter()
            .find(|model| model["slug"] == "gpt-hidden")
            .unwrap()["visibility"],
        "hide"
    );
    assert!(models.iter().any(|model| model["slug"] == "gpt-new"));
    let output = select(root, "official", &["--model-order=manual"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config = load_stored_config_from_path(&root.join("config.json"))
        .unwrap()
        .unwrap();
    assert_eq!(config.official_model_order, ModelOrder::Manual);
    assert_eq!(
        config.official_selected_models.unwrap(),
        ["gpt-5.5", "gpt-current", "gpt-new"]
    );
    let output = select(
        root,
        "official",
        &[
            "--model-order=manual",
            "--model=gpt-new",
            "--model=gpt-current",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let models = catalog_models(&catalog);
    assert_eq!(models[0]["slug"], "gpt-new");
    assert_eq!(models[1]["slug"], "gpt-current");
    assert!(models[0]["priority"].as_u64() < models[1]["priority"].as_u64());
    assert_eq!(models[1]["base_instructions"], "public instructions");
    assert_eq!(models[1]["context_window"], 500000);
    assert_eq!(models[1]["max_context_window"], 1000000);
    assert_eq!(models[1]["auto_compact_token_limit"], 450000);
    assert!(models.iter().any(|model| model["slug"] == "Opus 5.5-test"));
    fs::write(
        root.join("official-models.json"),
        serde_json::to_vec(&json!({
            "codex_mixin_source":"https://chatgpt.com/backend-api/codex/models",
            "codex_mixin_account_id":"other-account", "models":[{"slug":"gpt-5.5"}]
        }))
        .unwrap(),
    )
    .unwrap();
    let before = fs::read(&catalog).unwrap();
    let output = select(root, "test", &["--model-order=manual"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("current official account model catalog is missing")
    );
    assert_eq!(fs::read(&catalog).unwrap(), before);
    let stderr = String::from_utf8(output.stderr).unwrap();
    let envelope: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    assert_eq!(envelope["error"]["committed"], true);
    assert_eq!(
        envelope["error"]["stage"],
        "Codex model catalog synchronization"
    );
}
