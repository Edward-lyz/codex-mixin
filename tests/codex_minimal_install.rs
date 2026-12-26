use std::fs;
use std::time::Duration;

use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::{ProviderModel, ProviderModelSource, ProviderPreset};

mod common;

async fn codex_integration(root: &std::path::Path) -> serde_json::Value {
    let listed = common::tokio_cli(root)
        .args(["--no-tui", "--json-errors", "agent", "list", "--json"])
        .env("CODEX_CLI_PATH", root.join("not-a-codex-cli"))
        .output()
        .await
        .unwrap();
    assert!(listed.status.success(), "agent list failed");
    let report: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    let codex = report["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["id"] == "codex")
        .unwrap();
    codex["integration"].clone()
}

#[test]
fn codex_setup_help_explains_how_to_check_recorded_requests() {
    let directory = tempfile::tempdir().unwrap();
    for command in [["agent", "connect"], ["connect", "codex"]] {
        let output = common::cli(directory.path())
            .arg("--no-tui")
            .args(command)
            .arg("--help")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for hint in [
            "unverified",
            "Restart the Codex app",
            "new CLI session",
            "fresh chat",
            "usage --turns --json",
            "provider_id",
            "estimated_cost_usd",
        ] {
            assert!(help.contains(hint), "{command:?} help omitted {hint}");
        }
    }
    assert!(!directory.path().join("codex/config.toml").exists());
}

#[tokio::test]
async fn install_needs_only_config() {
    for (mode, recovery) in ["--custom-only", "--codex-oauth-proxy"]
        .into_iter()
        .flat_map(|mode| {
            [
                "normal",
                "legacy",
                "missing-config",
                "missing-home",
                "auth-conflict",
            ]
            .map(|recovery| (mode, recovery))
        })
    {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let home = root.join("codex");
        fs::create_dir_all(&home).unwrap();
        let config = home.join("config.toml");
        let original = if recovery == "normal" {
            "personality = 'pragmatic'\nmodel_providers = { existing = { name = 'mine', base_url = 'https://example.test' }, openai = { wire_api = 'responses', supports_websockets = false, model_catalog_url = 'https://chatgpt.com/models' } }\n"
        } else {
            "# User settings\npersonality = 'pragmatic'\nopenai_base_url = 'https://original.example/v1'\n[model_providers.existing]\nname = 'mine'\nbase_url = 'https://example.test'\n"
        };
        fs::write(&config, original).unwrap();
        let original_auth = r#"{"auth_mode":"apikey","OPENAI_API_KEY":"original-fixture-key"}"#;
        fs::write(home.join("auth.json"), original_auth).unwrap();
        let catalog_path = home.join("model-catalogs/mixin-models.json");
        fs::create_dir_all(catalog_path.parent().unwrap()).unwrap();
        let original_catalog = r#"{"unrelated":"existing catalog must survive"}"#;
        fs::write(&catalog_path, original_catalog).unwrap();
        fs::write(home.join("models_cache.json"), "not valid JSON").unwrap();
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let history = r#"{"type":"session_meta","payload":{"model_provider":"user-provider"}}"#;
        fs::write(sessions.join("history.jsonl"), history).unwrap();
        fs::write(home.join("state_5.sqlite"), "leave this database untouched").unwrap();
        let unavailable_cli = root.join("not-a-codex-cli");
        fs::write(&unavailable_cli, "not an executable").unwrap();
        let mut provider = ProviderPreset::Custom.create("static", "fixture-key");
        provider.base_url = "http://127.0.0.1:9".to_owned();
        provider.model_source = ProviderModelSource::Static;
        provider.selected_models = vec!["test-model".to_owned()];
        provider.cached_models = vec![ProviderModel {
            id: "test-model".to_owned(),
            ..Default::default()
        }];
        save_stored_config_to_path(
            &root.join("config.json"),
            &StoredGatewayConfig {
                gateway_bind: Some("127.0.0.1:8787".to_owned()),
                official_selected_models: Some(Vec::new()),
                providers: vec![provider],
                ..Default::default()
            },
        )
        .unwrap();
        if recovery == "normal" {
            for conflict in [
                "[model_providers.openai]\nbase_url = 'https://example.test'\n",
                "[model_providers.openai]\nmodel_catalog_url = 'https://chatgpt.com.example.test/models'\n",
            ] {
                fs::write(&config, conflict).unwrap();
                let rejected = common::tokio_cli(root)
                    .args(["--no-tui", "connect", "codex", mode, "--set-default"])
                    .env("CODEX_CLI_PATH", &unavailable_cli)
                    .output()
                    .await
                    .unwrap();
                assert!(!rejected.status.success(), "reserved override was accepted");
                assert!(
                    String::from_utf8_lossy(&rejected.stderr).contains("model_providers.openai")
                );
                assert_eq!(fs::read_to_string(&config).unwrap(), conflict);
                assert_eq!(fs::read_to_string(&catalog_path).unwrap(), original_catalog);
                assert_eq!(
                    fs::read_to_string(home.join("auth.json")).unwrap(),
                    original_auth
                );
            }
            fs::write(&config, original).unwrap();
        }
        if recovery == "legacy" {
            let headers = "http_headers = { user = 'keep' }\n";
            fs::write(
                home.join("config.toml.codex-mixin.backup"),
                format!("{original}[model_providers.openai]\n{headers}"),
            )
            .unwrap();
            fs::write(&config, format!(
                "# codex-mixin managed config.\nmodel_catalog_json = 'model-catalogs/mixin-models.json'\n\
                {original}[model_providers.openai]\n{headers}name = 'OpenAI'\nbase_url = 'http://127.0.0.1:8787/v1'\n\
                wire_api = 'responses'\nrequires_openai_auth = true\nsupports_websockets = true\n"
            )).unwrap();
            fs::remove_file(&catalog_path).unwrap();
            let snapshot = home.join("config.toml.codex-mixin.backup");
            let saved = fs::read_to_string(&snapshot).unwrap();
            let current = fs::read_to_string(&config).unwrap();
            fs::write(
                &snapshot,
                format!("{saved}model_catalog_url = 'https://chatgpt.com/removed'\n"),
            )
            .unwrap();
            let rejected = common::tokio_cli(root)
                .args(["--no-tui", "connect", "codex", mode, "--set-default"])
                .env("CODEX_CLI_PATH", &unavailable_cli)
                .output()
                .await
                .unwrap();
            assert!(!rejected.status.success());
            assert!(String::from_utf8_lossy(&rejected.stderr).contains("reconcile removed fields"));
            assert_eq!(fs::read_to_string(&config).unwrap(), current);
            fs::write(&snapshot, saved).unwrap();
        }
        if recovery == "missing-config" {
            assert_eq!(
                codex_integration(root).await["state"],
                "unmanaged",
                "{mode}"
            );
        }
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            common::tokio_cli(root)
                .args([
                    "--no-tui",
                    "connect",
                    "codex",
                    mode,
                    "--set-default",
                    "--config",
                ])
                .arg(&config)
                .args(["--base-url", "http://127.0.0.1:8787/v1"])
                .env(
                    "CODEX_CLI_PATH",
                    if recovery == "legacy" {
                        // Opt into native validation with a known CLI; never
                        // pick an arbitrary version from the test host's PATH.
                        std::env::var_os("CODEX_CLI_PATH")
                            .map(std::path::PathBuf::from)
                            .unwrap_or_else(|| unavailable_cli.clone())
                    } else {
                        unavailable_cli.clone()
                    },
                )
                .env(
                    "CODEX_GATEWAY_MODEL_METADATA_URL",
                    "http://127.0.0.1:9/models.json",
                )
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            output.status.success(),
            "{mode}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let document = fs::read_to_string(&config)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert_eq!(document["personality"].as_str(), Some("pragmatic"));
        assert_eq!(
            document["model_providers"]["existing"]["base_url"].as_str(),
            Some("https://example.test")
        );
        assert_eq!(document["model"].as_str(), Some("test-model-static"));
        if recovery == "legacy" {
            assert!(document["model_providers"].get("openai").is_none());
            assert_eq!(
                document["model_providers"]["openai-custom"]["name"].as_str(),
                Some("openai-custom")
            );
            assert_eq!(
                document["model_providers"]["openai-custom"]["http_headers"]["user"].as_str(),
                Some("keep")
            );
        }
        if mode == "--codex-oauth-proxy" {
            assert_eq!(document["model_provider"].as_str(), Some("openai"));
            assert_eq!(
                document["openai_base_url"].as_str(),
                Some("http://127.0.0.1:8787/v1")
            );
            if recovery == "normal" {
                assert_eq!(
                    document["model_providers"]["openai"]["wire_api"].as_str(),
                    Some("responses")
                );
            } else {
                assert!(document["model_providers"].get("openai").is_none());
            }
        } else {
            assert!(document.get("openai_base_url").is_none());
        }
        let catalog = document["model_catalog_json"].as_str().unwrap();
        let catalog: serde_json::Value =
            serde_json::from_slice(&fs::read(catalog).unwrap()).unwrap();
        assert!(
            catalog["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|model| model["slug"] == "test-model-static")
        );
        assert_eq!(
            fs::read_to_string(home.join("models_cache.json")).unwrap(),
            "not valid JSON"
        );
        assert_eq!(
            fs::read_to_string(sessions.join("history.jsonl")).unwrap(),
            history
        );
        assert_eq!(
            fs::read_to_string(home.join("state_5.sqlite")).unwrap(),
            "leave this database untouched"
        );
        let installed_config = fs::read(&config).unwrap();
        if recovery == "missing-config" {
            // The panel must wait for this post-install read before offering
            // another change. Reading the new mode must leave the file alone.
            let active = codex_integration(root).await;
            assert_eq!(active["state"], "managed", "{mode}");
            let expected = if mode == "--custom-only" {
                "custom_only"
            } else {
                "codex_oauth_proxy"
            };
            assert_eq!(active["mode"], expected);
            assert_eq!(fs::read(&config).unwrap(), installed_config);
            fs::remove_file(&config).unwrap();
            assert_eq!(codex_integration(root).await["state"], "drift", "{mode}");
            assert!(!config.exists(), "listing agents recreated the config");
        } else if recovery == "missing-home" {
            fs::remove_dir_all(&home).unwrap();
        } else if recovery == "auth-conflict" {
            fs::remove_file(home.join("auth.json")).unwrap();
            fs::create_dir(home.join("auth.json")).unwrap();
            let rejected = common::tokio_cli(root)
                .args(["--no-tui", "uninstall-codex", "--config"])
                .arg(&config)
                .output()
                .await
                .unwrap();
            assert!(!rejected.status.success(), "{mode}: invalid auth must fail");
            assert_eq!(
                fs::read(&config).unwrap(),
                installed_config,
                "{mode}: failed disconnect must leave the managed config intact"
            );
            fs::remove_dir(home.join("auth.json")).unwrap();
        }
        let removed = common::tokio_cli(root)
            .args(["--no-tui", "uninstall-codex", "--config"])
            .arg(&config)
            .env("CODEX_CLI_PATH", &unavailable_cli)
            .output()
            .await
            .unwrap();
        assert!(
            removed.status.success(),
            "{mode}/{recovery}: {}",
            String::from_utf8_lossy(&removed.stderr)
        );
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "model_provider = \"openai\"\n"
        );
        assert!(
            !catalog_path.exists(),
            "{mode}/{recovery}: Mixin catalog must be removed"
        );
        // Custom mode replaced auth.json with the Mixin placeholder, which
        // disconnect removes; proxy mode kept the real login in place. The
        // auth-conflict case deleted auth.json before disconnecting.
        if matches!(recovery, "missing-home" | "auth-conflict") || mode == "--custom-only" {
            assert!(!home.join("auth.json").exists());
        } else {
            assert_eq!(
                fs::read_to_string(home.join("auth.json")).unwrap(),
                original_auth
            );
        }
        if recovery != "missing-home" {
            let migrated: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(sessions.join("history.jsonl")).unwrap())
                    .unwrap();
            assert_eq!(migrated["payload"]["model_provider"], "openai");
            assert_eq!(
                fs::read_to_string(home.join("state_5.sqlite")).unwrap(),
                "leave this database untouched"
            );
        }
    }
}
