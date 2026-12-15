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

fn prepare_persistent(root: &Path) -> (std::path::PathBuf, Value) {
    let catalog = prepare(root, true);
    let path = root.join("config.json");
    let mut config = load_stored_config_from_path(&path).unwrap().unwrap();
    let provider = &mut config.providers[0];
    provider.selected_models = [
        "gpt-6.3-astra",
        "gpt-6.3-astra-other",
        "gpt-old-custom",
        "gpt-off",
    ]
    .map(str::to_owned)
    .to_vec();
    provider.cached_models = provider
        .selected_models
        .iter()
        .map(|id| ProviderModel {
            id: id.clone(),
            supports_thinking: Some(id != "gpt-off"),
            supports_function_tools: Some(true),
            ..Default::default()
        })
        .collect();
    save_stored_config_to_path(&path, &config).unwrap();
    let astra = json!({"slug":"gpt-6.3-astra", "visibility":"list",
        "supported_reasoning_levels":[{"effort":"persistent","description":"Keep working"}],
        "model_messages":{"instructions_template":"native", "persistent_instructions":"specific",
            "persistent_turn_budget":{"budget_seconds":86400,"refresh_interval_seconds":43200,
                "instructions":"Keep working", "deadline_template":"Deadline: {{ deadline }}"}}});
    let generic = json!({"slug":"gpt-5.4-mini", "visibility":"list",
        "model_messages":{"instructions_template":"generic", "persistent_instructions":"generic mode"}});
    (catalog, json!({"models":[astra, generic]}))
}

fn sync_models(root: &Path, catalog: &Path, official: &Value) -> Vec<Value> {
    fs::write(
        root.join("official-template.json"),
        serde_json::to_vec(official).unwrap(),
    )
    .unwrap();
    let output = select(root, "test", &["--model-order=family"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    catalog_models(catalog)
}

fn assert_persistent(models: &[Value], upstream: &str, expected: Option<&Value>) {
    let slug = format!("{upstream}-test");
    let model = models.iter().find(|m| m["slug"] == slug).unwrap();
    let levels = model["supported_reasoning_levels"].as_array().unwrap();
    assert!(levels.iter().any(|l| l["effort"] == "ultra"));
    assert_eq!(
        levels.iter().find(|l| l["effort"] == "persistent"),
        expected.map(|m| &m["supported_reasoning_levels"][0]),
        "{slug}"
    );
    for key in ["persistent_turn_budget", "persistent_instructions"] {
        assert_eq!(
            model["model_messages"].get(key),
            expected.and_then(|m| m["model_messages"].get(key)),
            "{slug}: {key}"
        );
    }
}

#[test]
fn custom_gpt_ignores_official_selection_for_persistent_capabilities() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (catalog, official) = prepare_persistent(root);
    fs::write(
        root.join("codex/auth.json"),
        serde_json::to_vec(&json!({"tokens":{
        "access_token":"fixture-token", "account_id":"fixture-account"}}))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        root.join("official-models.json"),
        serde_json::to_vec(&json!({
        "codex_mixin_source":"https://chatgpt.com/backend-api/codex/models",
        "codex_mixin_account_id":"fixture-account", "models":official["models"]}))
        .unwrap(),
    )
    .unwrap();
    sync_models(root, &catalog, &official);
    for visible in [true, false, true] {
        let mut args = vec!["--model=gpt-5.4-mini"];
        if visible {
            args.push("--model=gpt-6.3-astra");
        }
        let output = select(root, "official", &args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let models = catalog_models(&catalog);
        assert_eq!(models.iter().any(|m| m["slug"] == "gpt-6.3-astra"), visible);
        assert_persistent(&models, "gpt-6.3-astra", Some(&official["models"][0]));
    }
}

#[test]
fn fixed_deadlines_preserve_missing_null_and_zero_refresh_intervals() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (catalog, mut official) = prepare_persistent(root);
    for (interval, valid) in [
        (None, true),
        (Some(Value::Null), true),
        (Some(json!(0)), true),
        (Some(json!(u64::from(u32::MAX) + 1)), false),
    ] {
        let budget = &mut official["models"][0]["model_messages"]["persistent_turn_budget"];
        budget
            .as_object_mut()
            .unwrap()
            .remove("refresh_interval_seconds");
        if let Some(value) = interval {
            budget["refresh_interval_seconds"] = value;
        }
        let models = sync_models(root, &catalog, &official);
        assert_persistent(
            &models,
            "gpt-6.3-astra",
            valid.then_some(&official["models"][0]),
        );
    }
}

#[test]
fn legacy_custom_entries_cannot_supply_persistent_capabilities() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (catalog, mut official) = prepare_persistent(root);
    official["models"][0]["slug"] = json!("gpt-old-custom");
    let models = sync_models(root, &catalog, &official);
    assert_persistent(&models, "gpt-old-custom", None);
}

#[test]
fn custom_gpt_inherits_only_its_own_persistent_messages_on_sync() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (catalog, mut official) = prepare_persistent(root);
    let mut disabled = official["models"][0].clone();
    disabled["slug"] = json!("gpt-off");
    official["models"].as_array_mut().unwrap().push(disabled);
    for instructions in [Some("specific"), Some(""), None] {
        let messages = official["models"][0]["model_messages"]
            .as_object_mut()
            .unwrap();
        messages.remove("persistent_instructions");
        if let Some(value) = instructions {
            messages.insert("persistent_instructions".into(), json!(value));
        }
        let models = sync_models(root, &catalog, &official);
        assert_persistent(&models, "gpt-6.3-astra", Some(&official["models"][0]));
        assert_persistent(&models, "gpt-6.3-astra-other", None);
        assert_persistent(&models, "gpt-off", None);
        let custom = models
            .iter()
            .find(|m| m["slug"] == "gpt-6.3-astra-test")
            .unwrap();
        assert_eq!(custom["model_messages"]["instructions_template"], "generic");
    }
    official["models"][0]["supported_reasoning_levels"] = json!([]);
    let models = sync_models(root, &catalog, &official);
    assert_persistent(&models, "gpt-6.3-astra", None);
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
