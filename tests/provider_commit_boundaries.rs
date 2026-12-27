use std::fs;

use codex_mixin::config::{
    StoredGatewayConfig, load_stored_config_from_path, save_stored_config_to_path,
};
use codex_mixin::provider::{CacheWarmupPolicy, ProviderModel, ProviderPreset, QuotaWarmupPolicy};

mod common;
#[path = "../desktop/src/pages/connection/draft.rs"]
mod connection_draft;

fn list_providers(root: &std::path::Path, config_path: &std::path::Path) -> serde_json::Value {
    let output = common::cli(root)
        .args(["--no-tui", "--json-errors", "providers", "list", "--json"])
        .env("CODEX_GATEWAY_CONFIG", config_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn listed_provider<'a>(listing: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    listing["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == id)
        .unwrap_or_else(|| panic!("provider {id} missing from listing"))
}

#[test]
fn retained_go_connection_never_replays_a_cleared_cookie() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config = root.join("config.json");
    let mut go = ProviderPreset::OpenCodeGo.create("go", "synthetic-key");
    go.base_url = "http://127.0.0.1:9/zen/go".to_owned();
    save_stored_config_to_path(
        &config,
        &StoredGatewayConfig {
            providers: vec![go],
            ..Default::default()
        },
    )
    .unwrap();

    // Retain one desktop draft across CLI saves and provider snapshots.
    let mut edits = connection_draft::Edits::default();
    let mut cookie = String::new();
    // Delay each provider-list snapshot by one additional save: W1 is not
    // visible when cleared, then its stale presence arrives after that clear.
    let mut listings = std::collections::VecDeque::from([false, false]);
    for (workspace, name, typed, expect_ok) in [
        ("wrk_1", "First", Some("synthetic-cookie-1"), true),
        ("", "First", None, true),
        ("", "Renamed", None, true),
        ("wrk_2", "Renamed", None, false),
        // A failed save keeps a newly typed cookie for the corrected retry.
        ("", "Renamed", Some("synthetic-cookie-2"), false),
        ("wrk_2", "Renamed", None, true),
        // C3, typed while C2 was committing, is the next value actually sent.
        ("wrk_2", "Next", None, true),
    ] {
        edits.changed();
        if let Some(value) = typed {
            cookie = value.to_owned();
            edits.cookie_changed();
        }
        let mut args = vec!["--display-name".to_owned(), name.to_owned()];
        let saved_workspace = edits.saved_workspace(listings.pop_front().unwrap());
        connection_draft::billing_args(&mut args, saved_workspace, workspace.to_owned(), |args| {
            if !cookie.is_empty() {
                args.extend([
                    "--quota-auth-cookie".to_owned(),
                    "@env:CM_QUOTA_COOKIE".to_owned(),
                ]);
            }
        });
        let submitted = edits.revision();
        let output = common::cli(root)
            .args(["--no-tui", "--json-errors", "provider", "update", "go"])
            .args(args)
            .env("CM_QUOTA_COOKIE", &cookie)
            .output()
            .unwrap();
        let ok = output.status.success();
        assert!(!String::from_utf8_lossy(&output.stdout).contains("synthetic-cookie"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("synthetic-cookie"));
        assert_eq!(ok, expect_ok, "{workspace} / {name}");

        // A retained editor can receive more input before it processes the
        // CLI reply. Clearing W1 must not keep C1. Typing C3 must keep C3.
        let changed_workspace = workspace == "wrk_1";
        let changed_cookie = ok && workspace == "wrk_2" && name == "Renamed";
        if changed_workspace {
            edits.changed();
        }
        if changed_cookie {
            cookie = "synthetic-cookie-3".to_owned();
            edits.cookie_changed();
        }
        let mut input_reset = false;
        edits.finish_save(
            submitted,
            ok,
            Some(!workspace.is_empty()),
            |keep_new_text| {
                input_reset = true;
                assert_eq!(keep_new_text, changed_cookie);
                if !keep_new_text {
                    cookie.clear();
                }
            },
        );
        // GPUI set_value runs on every confirmed Go save, including when
        // preserving C3. Failed saves leave both the input and its history alone.
        assert_eq!(input_reset, ok);
        assert_eq!(edits.is_dirty(), !ok || changed_workspace || changed_cookie);
        if !ok {
            let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(envelope["error"]["committed"], false);
            assert_eq!(cookie, typed.unwrap_or_default());
        } else if changed_cookie {
            assert_eq!(cookie, "synthetic-cookie-3");
        } else {
            assert!(cookie.is_empty());
        }
        let listing = list_providers(root, &config);
        let saved = listed_provider(&listing, "go");
        assert_eq!(saved["display_name"], name);
        let persisted = saved["quota_workspace_id"].is_string();
        listings.push_back(persisted);
        assert_eq!(persisted, ok && !workspace.is_empty());
        assert_eq!(saved["quota_auth_cookie_configured"], persisted);
        if persisted {
            assert_eq!(saved["quota_workspace_id"], workspace);
        }
    }
    let stored = load_stored_config_from_path(&config).unwrap().unwrap();
    assert_eq!(
        stored.providers[0].quota_auth_cookie.as_deref(),
        Some("synthetic-cookie-3")
    );

    // Once the CLI list settles, a later external edit is authoritative again.
    let result = common::cli(root)
        .args([
            "--no-tui",
            "provider",
            "update",
            "go",
            "--clear-quota-workspace-id",
            "--clear-quota-auth-cookie",
        ])
        .output()
        .unwrap();
    assert!(result.status.success());
    let listing = list_providers(root, &config);
    let saved = listed_provider(&listing, "go");
    edits.accept_fresh_listing();
    assert!(!edits.saved_workspace(saved["quota_workspace_id"].is_string()));
    assert_eq!(saved["quota_auth_cookie_configured"], false);
}

#[test]
fn provider_update_persists_cache_and_quota_warmup() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("gateway.json");
    let agy_model = "gemini-3.8-flash-high";
    let openai_model = "gpt-5.5";
    let mut agy = ProviderPreset::Agy.create("agy", "");
    agy.selected_models = vec![agy_model.to_owned()];
    agy.cached_models = vec![ProviderModel {
        id: agy_model.to_owned(),
        ..ProviderModel::default()
    }];
    let mut openai = ProviderPreset::OpenAi.create("openai-work", "");
    openai.selected_models = vec![openai_model.to_owned()];
    openai.cached_models = vec![ProviderModel {
        id: openai_model.to_owned(),
        ..ProviderModel::default()
    }];
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            providers: vec![agy, openai],
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();

    let defaults = list_providers(directory.path(), &config_path);
    assert_eq!(
        listed_provider(&defaults, "agy")["cache_warmup"],
        serde_json::Value::Null
    );
    assert_eq!(
        listed_provider(&defaults, "openai-work")["quota_warmup"],
        serde_json::Value::Null
    );

    let output = common::cli(directory.path())
        .args([
            "--no-tui",
            "--json-errors",
            "providers",
            "update",
            "agy",
            "--cache-warmup",
            "false",
            "--cache-warmup-interval-seconds",
            "45",
            "--cache-warmup-max-duration-seconds",
            "120",
        ])
        .env("CODEX_GATEWAY_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = common::cli(directory.path())
        .args([
            "--no-tui",
            "--json-errors",
            "providers",
            "update",
            "openai-work",
            "--quota-warmup",
            "true",
            "--quota-warmup-times",
            "09:00,18:00",
            "--quota-warmup-model",
            openai_model,
        ])
        .env("CODEX_GATEWAY_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
    let agy = stored
        .providers
        .iter()
        .find(|provider| provider.id == "agy")
        .unwrap();
    assert_eq!(
        agy.cache_warmup,
        Some(CacheWarmupPolicy {
            enabled: false,
            interval_seconds: 45,
            max_duration_seconds: 120,
        })
    );
    let openai = stored
        .providers
        .iter()
        .find(|provider| provider.id == "openai-work")
        .unwrap();
    assert_eq!(
        openai.quota_warmup,
        Some(QuotaWarmupPolicy {
            enabled: true,
            local_times: vec!["09:00".to_owned(), "18:00".to_owned()],
            model: Some(openai_model.to_owned()),
        })
    );

    let listing = list_providers(directory.path(), &config_path);
    assert_eq!(
        listed_provider(&listing, "agy")["cache_warmup"],
        serde_json::json!({
            "enabled": false,
            "interval_seconds": 45,
            "max_duration_seconds": 120
        })
    );
    assert_eq!(
        listed_provider(&listing, "openai-work")["quota_warmup"],
        serde_json::json!({
            "enabled": true,
            "local_times": ["09:00", "18:00"],
            "model": openai_model
        })
    );

    let output = common::cli(directory.path())
        .args([
            "--no-tui",
            "--json-errors",
            "providers",
            "update",
            "openai-work",
            "--quota-warmup",
            "false",
            "--clear-quota-warmup-times",
        ])
        .env("CODEX_GATEWAY_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
    let openai = stored
        .providers
        .iter()
        .find(|provider| provider.id == "openai-work")
        .unwrap();
    assert_eq!(
        openai.quota_warmup,
        Some(QuotaWarmupPolicy {
            enabled: false,
            local_times: Vec::new(),
            model: Some(openai_model.to_owned()),
        })
    );

    let output = common::cli(directory.path())
        .args([
            "--no-tui",
            "--json-errors",
            "providers",
            "update",
            "openai-work",
            "--quota-warmup",
            "false",
            "--clear-quota-warmup-model",
        ])
        .env("CODEX_GATEWAY_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
    let openai = stored
        .providers
        .iter()
        .find(|provider| provider.id == "openai-work")
        .unwrap();
    assert_eq!(
        openai.quota_warmup,
        Some(QuotaWarmupPolicy {
            enabled: false,
            local_times: Vec::new(),
            model: None,
        })
    );
}

#[test]
fn provider_update_enables_cache_warmup_for_custom_provider() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("gateway.json");
    let mut custom = ProviderPreset::Custom.create("custom", "upstream-key");
    custom.base_url = "http://127.0.0.1:9".to_owned();
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            providers: vec![custom],
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();

    let output = common::cli(directory.path())
        .args([
            "--no-tui",
            "--json-errors",
            "providers",
            "update",
            "custom",
            "--cache-warmup",
            "true",
        ])
        .env("CODEX_GATEWAY_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
    assert!(
        stored.providers[0]
            .cache_warmup
            .is_some_and(|policy| policy.enabled)
    );
}

#[test]
fn provider_update_expands_panel_secret_references() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.json");
    let mut provider = ProviderPreset::BaiduOneApi.create("baidu-oneapi", "original-key");
    provider.quota_username = Some("test-user".to_owned());
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            providers: vec![provider],
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();

    for key_args in [
        vec!["--key=@env:CODEX_MIXIN_PANEL_SECRET_0"],
        vec!["--key", "@env:CODEX_MIXIN_PANEL_SECRET_0"],
    ] {
        let secret = "test-key=with spaces=@env:literal";
        let output = common::cli(directory.path())
            .args([
                "--no-tui",
                "--json-errors",
                "providers",
                "update",
                "baidu-oneapi",
            ])
            .args(key_args)
            .env("CODEX_MIXIN_PANEL_SECRET_0", secret)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains(secret));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
        let stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
        assert_eq!(stored.providers[0].auth.api_key, secret);
    }
}

#[test]
fn unresolved_panel_secret_fails_before_commit() {
    let directory = tempfile::tempdir().unwrap();
    for reference in ["--key=@env:CODEX_MIXIN_PANEL_SECRET_0", "--key=@env:"] {
        let output = common::cli(directory.path())
            .args([
                "--no-tui",
                "--json-errors",
                "providers",
                "add",
                "--preset=baidu-oneapi",
                "--quota-username=test-user",
                reference,
            ])
            .env_remove("CODEX_MIXIN_PANEL_SECRET_0")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(envelope["error"]["code"], "invalid_arguments");
        assert_eq!(envelope["error"]["committed"], false);
        assert!(!directory.path().join("config.json").exists());
    }
}

fn add_provider_with_blocked_cache(cache_name: &str) {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("gateway.json");
    fs::create_dir(directory.path().join(cache_name)).unwrap();

    let output = common::cli(directory.path())
        .args([
            "providers",
            "add",
            "--preset",
            "custom",
            "--id",
            "review",
            "--key",
            "upstream-key",
            "--base-url",
            "http://127.0.0.1:9",
            "--protocol",
            "open_ai_chat",
            "--model",
            "static-model",
        ])
        .env("CODEX_GATEWAY_CONFIG", &config_path)
        .env("CODEX_HOME", directory.path().join("codex"))
        .env("HOME", directory.path().join("home"))
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("configuration was saved"), "{stderr}");
    assert!(stderr.contains("cache invalidation"), "{stderr}");
    let stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
    assert_eq!(stored.providers.len(), 1);
    assert_eq!(stored.providers[0].id, "review");
    assert_eq!(stored.providers[0].api_path, "/v1/chat/completions");
}

#[test]
fn add_reports_web_search_cache_failure_after_commit() {
    add_provider_with_blocked_cache("web-search-capabilities.json");
}

#[test]
fn add_reports_provider_cache_failure_after_commit() {
    add_provider_with_blocked_cache("provider-capabilities.json");
}
