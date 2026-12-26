use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::process::Command;

use codex_mixin::config::{
    StoredGatewayConfig, load_stored_config_from_path, save_stored_config_to_path,
};
use codex_mixin::provider::{ProviderModel, ProviderPreset};
use serde_json::{Value, json};

mod common;

fn configure_claude_gateway(root: &Path) {
    let mut provider = ProviderPreset::Custom.create("fixture", "fixture-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.model_source = codex_mixin::provider::ProviderModelSource::Static;
    provider.cached_models = vec![ProviderModel {
        id: "test-model".to_owned(),
        context_window: Some(64_000),
        ..Default::default()
    }];
    provider.selected_models = vec!["test-model".to_owned()];
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            gateway_bind: Some("127.0.0.1:0".to_owned()),
            gateway_api_key: Some("fixture-gateway-key".to_owned()),
            providers: vec![provider],
            official_selected_models: Some(Vec::new()),
            ..Default::default()
        },
    )
    .unwrap();
}

async fn claude_cli(root: &Path, profile: &Path, args: &[&str]) -> Output {
    let mut command = common::tokio_cli(root);
    command
        .current_dir(root)
        .env("CLAUDE_CONFIG_DIR", profile)
        .args(["--no-tui", "--json-errors"])
        .args(args);
    run_cli(command, args, root).await
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn claude_config_dir_scopes_connection_and_disconnect() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    configure_claude_gateway(&root);
    let config = root.join("config.json");
    let personal = root.join("home/.claude/settings.json");
    let work = root.join("work profile");
    let settings = work.join("settings.json");
    let credentials = work.join(".credentials.json");
    fs::create_dir_all(personal.parent().unwrap()).unwrap();
    fs::create_dir_all(&work).unwrap();
    let untouched = br#"{"model":"personal","theme":"light"}"#;
    let mut original = json!({
        "model": "work",
        "theme": "dark",
        "env": {"ANTHROPIC_AUTH_TOKEN": "original", "KEEP": "yes"},
        "hooks": {"Stop": [{"hooks": [{"type":"command", "command":"user-hook"}]}]}
    });
    fs::write(&personal, untouched).unwrap();
    fs::write(&settings, serde_json::to_vec(&original).unwrap()).unwrap();
    let login = br#"{"unmanaged":"preserve"}"#;
    fs::write(&credentials, login).unwrap();
    let connected = claude_cli(&root, &work, &["agent", "connect", "claude"]).await;
    let stopped = claude_cli(&root, &work, &["service", "stop", "--force"]).await;
    assert_success(&connected);
    assert_success(&stopped);
    assert!(
        fs::read(&personal).unwrap() == untouched,
        "changed the default Claude profile"
    );
    let mut active: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    assert_eq!(active["model"], "test-model-fixture");
    assert_eq!(active["env"]["KEEP"], "yes");
    assert_eq!(active["hooks"], original["hooks"]);
    let stored = load_stored_config_from_path(&config).unwrap().unwrap();
    let key = stored.gateway_client_keys.claude.unwrap();
    assert!(active["env"]["ANTHROPIC_AUTH_TOKEN"] == key);
    assert!(fs::read(&credentials).unwrap() == login);
    let status = ["connect", "status"];
    let installed = claude_cli(&root, &work, &status).await;
    assert_success(&installed);
    assert!(String::from_utf8_lossy(&installed.stdout).contains("work profile"));
    let other = claude_cli(
        &root,
        &work,
        &[
            "connect",
            "status",
            "--settings-path",
            "home/.claude/settings.json",
        ],
    )
    .await;
    assert_success(&other);
    assert!(String::from_utf8_lossy(&other.stdout).contains("not installed"));
    let default_profile = claude_cli(&root, Path::new(""), &status).await;
    assert_success(&default_profile);
    assert!(String::from_utf8_lossy(&default_profile.stdout).contains("not installed"));

    active["theme"] = json!("system");
    fs::write(&settings, serde_json::to_vec(&active).unwrap()).unwrap();
    assert_success(&claude_cli(&root, &work, &["agent", "disconnect", "claude"]).await);
    let restored: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    original["theme"] = json!("system");
    assert!(restored == original, "did not restore work settings");
    assert!(fs::read(&personal).unwrap() == untouched);
    assert!(fs::read(&credentials).unwrap() == login);
    let stored = load_stored_config_from_path(&config).unwrap().unwrap();
    assert!(stored.gateway_client_keys.claude.is_none());
}

#[tokio::test]
async fn claude_rejects_relative_config_dir_before_writes_unless_path_is_explicit() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    configure_claude_gateway(&root);
    let config = root.join("config.json");
    let before = fs::read(&config).unwrap();
    let relative = Path::new("project-profile");
    for args in [
        &["agent", "connect", "claude"][..],
        &["connect", "claude"],
        &["agent", "disconnect", "claude"],
    ] {
        let output = claude_cli(&root, relative, args).await;
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("CLAUDE_CONFIG_DIR must be an absolute path")
        );
        assert!(fs::read(&config).unwrap() == before);
        assert!(!root.join("runtime.json").exists());
    }
    for args in [
        &[
            "connect",
            "claude",
            "--settings-path",
            "explicit/settings.json",
        ][..],
        &[
            "connect",
            "remove",
            "claude",
            "--settings-path",
            "explicit/settings.json",
        ],
    ] {
        assert_success(&claude_cli(&root, relative, args).await);
    }
    assert!(root.join("explicit/settings.json").is_file());
    assert!(!root.join("project-profile").exists());
    assert!(!root.join("home/.claude/settings.json").exists());
}

async fn start_claude_gateway(root: &Path, profile: &Path) -> common::Gateway {
    let gateway = common::Gateway(
        common::tokio_cli(root)
            .env("CLAUDE_CONFIG_DIR", profile)
            .args(["start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        while !root.join("runtime.json").is_file() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("isolated gateway did not start");
    gateway
}

async fn wait_for_claude_auth(base_url: &str, key: &str, expected: reqwest::StatusCode) {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let endpoint = format!("{base_url}/v1/model-benchmarks");
    // The running gateway reloads client credentials asynchronously.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if client
                .get(&endpoint)
                .bearer_auth(key)
                .send()
                .await
                .is_ok_and(|response| response.status() == expected)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("gateway did not pick up the expected Claude access");
}

#[tokio::test]
async fn claude_profiles_share_access_until_the_last_disconnect() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    configure_claude_gateway(&root);
    let config = root.join("config.json");
    let profile = root.join("personal");
    let personal = profile.join("settings.json");
    let work = root.join("work/settings.json");
    let connect_work = ["connect", "claude", "--settings-path", "work/settings.json"];
    let remove = [
        "connect",
        "remove",
        "claude",
        "--settings-path",
        "work/settings.json",
    ];
    assert_success(&claude_cli(&root, &profile, &["config", "export", "before.backup"]).await);
    assert_success(&claude_cli(&root, &profile, &["connect", "claude"]).await);
    assert_success(&claude_cli(&root, &profile, &connect_work).await);
    let previous = fs::read(&personal).unwrap();
    assert_success(&claude_cli(&root, &profile, &["config", "import", "before.backup"]).await);
    let imported = load_stored_config_from_path(&config).unwrap().unwrap();
    assert!(imported.gateway_client_keys.claude.is_none());
    assert_success(&claude_cli(&root, &profile, &remove).await);
    assert!(fs::read(&personal).unwrap() == previous);

    // Startup must reissue the key and register the still-managed personal
    // profile before a second connect/disconnect can revoke that credential.
    // Its background catalog refresh may also legitimately rewrite this file
    // after runtime.json appears. Observe a real refresh before testing the
    // byte-for-byte isolation of subsequent explicit profile commands.
    let original: Value = serde_json::from_slice(&previous).unwrap();
    assert!(original["modelPicker"].is_object());
    let mut stale = original.clone();
    stale.as_object_mut().unwrap().remove("modelPicker");
    fs::write(&personal, serde_json::to_vec(&stale).unwrap()).unwrap();
    let _gateway = start_claude_gateway(&root, &profile).await;
    let mut active = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let current: Value = serde_json::from_slice(&fs::read(&personal).unwrap()).unwrap();
            if current["modelPicker"] == original["modelPicker"] {
                break current;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("startup did not restore the personal profile's model picker");
    assert!(active["env"]["ANTHROPIC_AUTH_TOKEN"] != original["env"]["ANTHROPIC_AUTH_TOKEN"]);
    active["hooks"] = json!({"Stop":[{"hooks":[{"type":"command","command":"personal-hook"}]}]});
    let personal_bytes = serde_json::to_vec(&active).unwrap();
    fs::write(&personal, &personal_bytes).unwrap();
    let key = active["env"]["ANTHROPIC_AUTH_TOKEN"].as_str().unwrap();
    let base_url = active["env"]["ANTHROPIC_BASE_URL"].as_str().unwrap();
    for _ in 0..2 {
        assert_success(&claude_cli(&root, &profile, &connect_work).await);
        let settings: Value = serde_json::from_slice(&fs::read(&work).unwrap()).unwrap();
        assert!(settings["env"]["ANTHROPIC_AUTH_TOKEN"] == key);
        assert!(
            fs::read(&personal).unwrap() == personal_bytes,
            "connect rewrote the other profile"
        );
    }
    assert_success(&claude_cli(&root, &profile, &remove).await);
    assert!(
        fs::read(&personal).unwrap() == personal_bytes,
        "disconnect rewrote the other profile"
    );
    let stored = load_stored_config_from_path(&config).unwrap().unwrap();
    assert!(stored.gateway_client_keys.claude.as_deref() == Some(key));
    wait_for_claude_auth(base_url, key, reqwest::StatusCode::OK).await;
    assert_success(&claude_cli(&root, &profile, &["agent", "disconnect", "claude"]).await);
    let stored = load_stored_config_from_path(&config).unwrap().unwrap();
    assert!(stored.gateway_client_keys.claude.is_none());
    if cfg!(feature = "client-auth") {
        wait_for_claude_auth(base_url, key, reqwest::StatusCode::UNAUTHORIZED).await;
    }
}

#[tokio::test]
async fn claude_model_refresh_reissues_only_the_selected_profiles_key_after_import() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    configure_claude_gateway(&root);
    let personal = root.join("personal");
    let work = root.join("work");
    assert_success(&claude_cli(&root, &personal, &["config", "export", "before.backup"]).await);
    for profile in [&personal, &work] {
        assert_success(&claude_cli(&root, profile, &["connect", "claude"]).await);
    }
    let original_work = fs::read(work.join("settings.json")).unwrap();
    assert_success(&claude_cli(&root, &personal, &["config", "import", "before.backup"]).await);
    assert_success(&claude_cli(&root, &personal, &["refresh-codex-catalog"]).await);
    let settings: Value =
        serde_json::from_slice(&fs::read(personal.join("settings.json")).unwrap()).unwrap();
    let key = settings["env"]["ANTHROPIC_AUTH_TOKEN"].as_str().unwrap();
    assert!(fs::read(work.join("settings.json")).unwrap() == original_work);
    let work_settings: Value = serde_json::from_slice(&original_work).unwrap();
    assert!(work_settings["env"]["ANTHROPIC_AUTH_TOKEN"] != key);
    assert_success(&claude_cli(&root, &work, &["agent", "disconnect", "claude"]).await);
    let stored = load_stored_config_from_path(&root.join("config.json"))
        .unwrap()
        .unwrap();
    assert!(stored.gateway_client_keys.claude.as_deref() == Some(key));
}

#[tokio::test]
async fn a_second_gateway_cannot_claim_a_claude_profile_during_start_or_refresh() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let owner = first.path().canonicalize().unwrap();
    let other = second.path().canonicalize().unwrap();
    configure_claude_gateway(&owner);
    configure_claude_gateway(&other);
    let profile = owner.join("personal");
    let path = profile.join("settings.json");
    let _owner_gateway = start_claude_gateway(&owner, &owner.join("unused")).await;
    assert_success(&claude_cli(&owner, &profile, &["connect", "claude"]).await);
    let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    // Background reporting sync runs even when catalog sync declines a
    // foreign profile. The original installation's command must survive.
    settings["hooks"] = json!({"Stop":[{"hooks":[
        {"type":"command", "command":"'first-install' report-hook --event stop"},
        {"type":"command", "command":"personal-hook"}
    ]}]});
    let before = serde_json::to_vec(&settings).unwrap();
    fs::write(&path, &before).unwrap();
    let _other_gateway = start_claude_gateway(&other, &profile).await;
    assert!(
        fs::read(&path).unwrap() == before,
        "startup changed another gateway's profile"
    );
    let refreshed = claude_cli(&other, &profile, &["refresh-codex-catalog"]).await;
    assert!(!refreshed.status.success());
    assert!(
        String::from_utf8_lossy(&refreshed.stderr).contains("reconnect this profile explicitly")
    );
    assert!(
        fs::read(&path).unwrap() == before,
        "refresh changed another gateway's profile"
    );
    let stored = load_stored_config_from_path(&other.join("config.json"))
        .unwrap()
        .unwrap();
    assert!(stored.gateway_client_keys.claude.is_none());
}

#[tokio::test]
async fn restoring_stop_refuses_to_strand_a_registered_claude_profile_without_its_marker() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    configure_claude_gateway(&root);
    let personal = root.join("personal");
    let work = root.join("work");
    let mut gateway = start_claude_gateway(&root, &root.join("unused")).await;
    for profile in [&personal, &work] {
        assert_success(&claude_cli(&root, profile, &["connect", "claude"]).await);
    }
    let personal_path = personal.join("settings.json");
    let work_path = work.join("settings.json");
    let before = fs::read(&personal_path).unwrap();
    let mut damaged: Value = serde_json::from_slice(&fs::read(&work_path).unwrap()).unwrap();
    damaged
        .as_object_mut()
        .unwrap()
        .remove("codex_mixin_managed");
    let work_bytes = serde_json::to_vec(&damaged).unwrap();
    fs::write(&work_path, &work_bytes).unwrap();
    let stop = ["service", "stop", "--force", "--restore-clients"];
    let blocked = claude_cli(&root, &personal, &stop).await;
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("managed marker is missing"));
    assert!(fs::read(&personal_path).unwrap() == before);
    assert!(fs::read(&work_path).unwrap() == work_bytes);
    assert!(gateway.0.try_wait().unwrap().is_none());
    let key = damaged["env"]["ANTHROPIC_AUTH_TOKEN"].as_str().unwrap();
    let stored = load_stored_config_from_path(&root.join("config.json"))
        .unwrap()
        .unwrap();
    assert!(stored.gateway_client_keys.claude.as_deref() == Some(key));
    let url = damaged["env"]["ANTHROPIC_BASE_URL"].as_str().unwrap();
    wait_for_claude_auth(url, key, reqwest::StatusCode::OK).await;
}

#[tokio::test]
async fn restoring_stop_validates_and_restores_all_owned_claude_profiles() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    configure_claude_gateway(&root);
    let personal = root.join("personal");
    let work = root.join("work");
    let other = root.join("other");
    let mut gateway = start_claude_gateway(&root, &personal).await;
    for profile in [&personal, &work, &other] {
        fs::create_dir_all(profile).unwrap();
        fs::write(
            profile.join("settings.json"),
            br#"{"theme":"dark","model":"saved"}"#,
        )
        .unwrap();
        assert_success(&claude_cli(&root, profile, &["connect", "claude"]).await);
    }
    let personal_path = personal.join("settings.json");
    let work_path = work.join("settings.json");
    let other_path = other.join("settings.json");
    let original_personal = fs::read(&personal_path).unwrap();
    let original_work = fs::read(&work_path).unwrap();
    // A previously registered path now belongs to another gateway.
    let mut foreign: Value = serde_json::from_slice(&fs::read(&other_path).unwrap()).unwrap();
    foreign["env"]["ANTHROPIC_AUTH_TOKEN"] = json!("other-fixture-key");
    foreign["env"]["ANTHROPIC_BASE_URL"] = json!("http://127.0.0.1:9");
    foreign["codex_mixin_managed"]["base_url"] = json!("http://127.0.0.1:9");
    let foreign_bytes = serde_json::to_vec(&foreign).unwrap();
    fs::write(&other_path, &foreign_bytes).unwrap();
    let stop = ["service", "stop", "--force", "--restore-clients"];
    let mut damaged: Value = serde_json::from_slice(&original_work).unwrap();
    damaged["codex_mixin_managed"]["previous_env"] = Value::Null;
    fs::write(&work_path, serde_json::to_vec(&damaged).unwrap()).unwrap();
    let blocked = claude_cli(&root, &personal, &stop).await;
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("previous env backup"));
    assert!(gateway.0.try_wait().unwrap().is_none());
    assert!(fs::read(&personal_path).unwrap() == original_personal);
    fs::write(&work_path, original_work).unwrap();
    // Reap the foreground child while the separate stop command checks its PID.
    let (stopped, exited) = tokio::join!(
        claude_cli(&root, &personal, &stop),
        tokio::time::timeout(Duration::from_secs(30), gateway.0.wait())
    );
    assert_success(&stopped);
    exited.expect("gateway did not stop").unwrap();
    for path in [personal_path, work_path] {
        let settings: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert!(settings == json!({"theme":"dark","model":"saved"}));
    }
    assert!(fs::read(&other_path).unwrap() == foreign_bytes);
    let stored = load_stored_config_from_path(&root.join("config.json"))
        .unwrap()
        .unwrap();
    assert!(stored.gateway_client_keys.claude.is_none());
}

#[tokio::test]
async fn oneapi_rate_labels_reach_native_client_configs() {
    use codex_mixin::provider::{ProviderModel, ProviderModelSource};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let root = root.as_path();
    let mut provider = ProviderPreset::BaiduOneApi.create("baidu-oneapi", "fixture-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.request_policy.baidu_auth_bridge = None;
    provider.request_policy.baidu_code_report = false;
    provider.quota_url = None;
    provider.selected_models = vec!["gpt-6.1-sol".to_owned(), "DeepSeek-V4.1-Flash".to_owned()];
    provider.cached_models = provider
        .selected_models
        .iter()
        .zip(["0.5x", "0.4x"])
        .map(|(id, ratio)| ProviderModel {
            id: id.clone(),
            display_name: Some(id.clone()),
            ratio: Some(ratio.to_owned()),
            context_window: Some(200_000),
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
    let buddy = root.join("workbuddy");
    fs::create_dir_all(&buddy).unwrap();
    let original = json!([{"id":"unrelated","name":"User Model","custom":true}]);
    fs::write(
        buddy.join("models.json"),
        serde_json::to_vec(&original).unwrap(),
    )
    .unwrap();
    let codebuddy = root.join("codebuddy");
    let pi = root.join("pi");
    let mut snapshots = Vec::new();
    for args in [
        vec!["agent", "connect", "workbuddy"],
        vec!["agent", "connect", "codebuddy"],
        vec!["connect", "pi", "--agent-dir", pi.to_str().unwrap()],
    ] {
        let mut command = common::tokio_cli(root);
        command
            .args(&args)
            .env("WORKBUDDY_CONFIG_DIR", &buddy)
            .env("CODEBUDDY_CONFIG_DIR", &codebuddy);
        let output = run_cli(command, &args, root).await;
        if !output.status.success() {
            let mut stop = common::tokio_cli(root);
            stop.args(["service", "stop", "--force"]);
            let _ = run_cli(stop, &["service", "stop", "--force"], root).await;
            panic!("{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        }
    }
    for path in [
        buddy.join("models.json"),
        codebuddy.join("models.json"),
        pi.join("models.json"),
    ] {
        snapshots.push(serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap());
    }
    for id in ["workbuddy", "codebuddy"] {
        let args = ["agent", "disconnect", id];
        let mut command = common::tokio_cli(root);
        command
            .args(args)
            .env("WORKBUDDY_CONFIG_DIR", &buddy)
            .env("CODEBUDDY_CONFIG_DIR", &codebuddy);
        let output = run_cli(command, &args, root).await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut stop = common::tokio_cli(root);
    stop.args(["service", "stop", "--force"]);
    let _ = run_cli(stop, &["service", "stop", "--force"], root).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(buddy.join("models.json")).unwrap()).unwrap(),
        original
    );
    for (index, models) in [
        &snapshots[0],
        &snapshots[1]["models"],
        &snapshots[2]["providers"]["codex-mixin"]["models"],
    ]
    .into_iter()
    .enumerate()
    {
        let models = models.as_array().unwrap();
        for (id, name, ratio) in [
            ("gpt-6.1-sol-baidu-oneapi", "GPT-6.1 Sol", "0.5x"),
            (
                "DeepSeek-V4.1-Flash-baidu-oneapi",
                "DeepSeek V4.1 Flash",
                "0.4x",
            ),
        ] {
            let model = models.iter().find(|model| model["id"] == id).unwrap();
            let name = if index < 2 {
                assert_eq!(model["credits"], ratio);
                assert_eq!(model["supportsReasoning"], true);
                assert_eq!(model["reasoning"]["defaultEffort"], "medium");
                assert_eq!(model["reasoning"]["canDisableThinking"], false);
                assert_eq!(
                    model["reasoning"]["supportedEfforts"],
                    json!(["low", "medium", "high", "xhigh", "max"])
                );
                id.to_owned()
            } else {
                format!("{name} ({ratio}) \u{b7} oneapi")
            };
            assert_eq!(model["name"], name);
        }
    }
}

#[tokio::test]
async fn official_contexts_reach_clients() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("gateway.json");
    let codex_home = directory.path().join("codex");
    fs::create_dir_all(&codex_home).unwrap();
    // Official models are only advertised when a ChatGPT OAuth login can serve
    // them, so the fixture needs real tokens rather than an empty auth.json.
    fs::write(
        codex_home.join("auth.json"),
        serde_json::to_vec(&json!({
            "tokens":{"access_token":"codex-oauth-token","account_id":"account-1"}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        directory.path().join("official-models.json"),
        serde_json::to_vec(&json!({
            "codex_mixin_source":"https://chatgpt.com/backend-api/codex/models",
            "codex_mixin_account_id":"account-1",
            "models":[{
            "slug":"gpt-test", "display_name":"GPT Test",
            "context_window":272000, "max_context_window":1050000
        }]}))
        .unwrap(),
    )
    .unwrap();
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            providers: vec![{
                let mut provider = ProviderPreset::Custom.create("unused", "fixture-key");
                provider.base_url = "http://127.0.0.1:9".to_owned();
                provider.enabled = false;
                provider
            }],
            official_selected_models: Some(vec!["gpt-test".to_owned()]),
            official_model_contexts: BTreeMap::from([("gpt-test".to_owned(), 1_000_000)]),
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();
    let claude_settings = directory.path().join("claude/settings.json");
    let pi_dir = directory.path().join("pi");
    let desktop_root = directory.path().join("desktop");
    let library = desktop_root.join("Claude-3p/configLibrary");
    fs::create_dir_all(&library).unwrap();
    let profile_path = library.join("be16e7b5-9352-4cca-a197-32a6e608d930.json");
    let orphan = json!({"sealed": "fixture-desktop-value", "custom": true});
    fs::write(&profile_path, serde_json::to_vec(&orphan).unwrap()).unwrap();
    let metadata_path = library.join("_meta.json");
    let original_metadata = json!({
        "appliedId": "user-profile",
        "entries": [{"id": "user-profile", "name": "User Profile"}],
        "custom": true
    });
    fs::write(
        &metadata_path,
        serde_json::to_vec(&original_metadata).unwrap(),
    )
    .unwrap();
    let desktop_config = desktop_root.join("Claude/claude_desktop_config.json");
    fs::create_dir_all(desktop_config.parent().unwrap()).unwrap();
    let original_config = json!({"theme": "dark", "deploymentMode": "original"});
    fs::write(
        &desktop_config,
        serde_json::to_vec(&original_config).unwrap(),
    )
    .unwrap();
    // Claude Desktop connect restarts a real gateway, which refreshes the
    // official catalog. Block outbound HTTP so the fixture catalog survives.
    let mixin = |args: &[&str]| {
        let mut command = common::tokio_cli(directory.path());
        command
            .kill_on_drop(true)
            .args(args)
            .env("CODEX_GATEWAY_CONFIG", &config_path)
            .env("CODEX_HOME", &codex_home);
        command
    };
    for (round, context) in [Some(1_000_000), Some(512_000), None]
        .into_iter()
        .enumerate()
    {
        let mut stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
        stored.official_model_contexts = context
            .map(|window| BTreeMap::from([("gpt-test".to_owned(), window)]))
            .unwrap_or_default();
        save_stored_config_to_path(&config_path, &stored).unwrap();
        for args in [
            vec![
                "connect",
                "claude",
                "--settings-path",
                claude_settings.to_str().unwrap(),
            ],
            vec!["connect", "pi", "--agent-dir", pi_dir.to_str().unwrap()],
            vec![
                "connect",
                "claude-desktop",
                "--config-root",
                desktop_root.to_str().unwrap(),
            ],
        ] {
            let output = run_cli(mixin(&args), &args, directory.path()).await;
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let claude: Value = serde_json::from_slice(&fs::read(&claude_settings).unwrap()).unwrap();
        let pi: Value =
            serde_json::from_slice(&fs::read(pi_dir.join("models.json")).unwrap()).unwrap();
        let profile: Value = serde_json::from_slice(
            &fs::read(
                desktop_root
                    .join("Claude-3p/configLibrary/be16e7b5-9352-4cca-a197-32a6e608d930.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            json!({
                "claude_model":claude["modelPicker"]["options"][0]["model"],
                "pi_context":pi["providers"]["codex-mixin"]["models"][0]["contextWindow"],
                "desktop_1m":profile["inferenceModels"][0]["supports1m"],
                "desktop_prefer_1m":profile["inferenceModels"][0]["prefer1m"],
                "desktop_behaves_as":profile["inferenceModels"][0]["behavesAs"]
            }),
            json!({"claude_model": if context == Some(1_000_000) { "gpt-test[1m]" } else { "gpt-test" }, "pi_context":context.unwrap_or(272000), "desktop_1m":context == Some(1_000_000), "desktop_prefer_1m":context == Some(1_000_000), "desktop_behaves_as": Value::Null})
        );
        let reconnect_args = [
            "connect",
            "claude-desktop",
            "--config-root",
            desktop_root.to_str().unwrap(),
        ];
        let reconnected = run_cli(mixin(&reconnect_args), &reconnect_args, directory.path()).await;
        assert!(
            reconnected.status.success(),
            "{}",
            String::from_utf8_lossy(&reconnected.stderr)
        );
        // Desktop rewrites the managed profile after it consumes it. A newly
        // created profile must still disappear on disconnect, allowing retry.
        fs::write(&profile_path, br#"{"sealed":"fixture-desktop-rewrite"}"#).unwrap();
        let remove_args = [
            "connect",
            "remove",
            "claude-desktop",
            "--config-root",
            desktop_root.to_str().unwrap(),
        ];
        let removed = run_cli(mixin(&remove_args), &remove_args, directory.path()).await;
        assert!(
            removed.status.success(),
            "{}",
            String::from_utf8_lossy(&removed.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&desktop_config).unwrap()).unwrap(),
            original_config
        );
        assert!(
            !library
                .join("be16e7b5-9352-4cca-a197-32a6e608d930.mixin-backup")
                .exists()
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&metadata_path).unwrap()).unwrap(),
            original_metadata
        );
        if round == 0 {
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(&profile_path).unwrap()).unwrap(),
                orphan
            );
            fs::remove_file(&profile_path).unwrap();
        } else {
            assert!(
                !profile_path.exists(),
                "Desktop rewrite must not leave an orphan profile"
            );
        }
    }
    let stop_args = ["service", "stop", "--force"];
    let stopped = run_cli(mixin(&stop_args), &stop_args, directory.path()).await;
    assert!(
        stopped.status.success(),
        "stop test gateway: {}",
        String::from_utf8_lossy(&stopped.stderr)
    );
}

#[tokio::test]
async fn desktop_effort_anchors_follow_model_versions() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("gateway.json");
    let codex_home = directory.path().join("codex");
    fs::create_dir_all(&codex_home).unwrap();
    let models = [
        ("Claude Haiku 5.5", 1_000_000, Some("claude-haiku-5-5")),
        ("Claude Haiku 4.5", 200_000, Some("claude-haiku-4-5")),
        ("Claude Sonnet 5.5", 1_000_000, Some("claude-sonnet-5-5")),
        ("Claude Fable 5.2", 1_000_000, Some("claude-fable-5-2")),
        ("custom-opus-router-7", 200_000, None),
        ("claude-sonnet-5", 1_000_000, Some("claude-sonnet-5")),
        ("Opus 4.8", 1_000_000, Some("claude-opus-4-8")),
        ("Opus 5", 1_000_000, Some("claude-opus-5")),
        ("Opus 5.5", 1_000_000, Some("claude-opus-5-5")),
        (
            "claude-opus-4-5-20251101",
            1_000_000,
            Some("claude-opus-4-5"),
        ),
        ("DeepSeek-V4.1-Flash", 1_000_000, None),
    ];
    let mut provider = ProviderPreset::Custom.create("fixture", "fixture-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.cached_models = models
        .iter()
        .map(|(id, context_window, _)| ProviderModel {
            id: (*id).to_owned(),
            context_window: Some(*context_window),
            ..ProviderModel::default()
        })
        .collect();
    provider.selected_models = models.iter().map(|(id, _, _)| (*id).to_owned()).collect();
    save_stored_config_to_path(
        &config_path,
        &StoredGatewayConfig {
            providers: vec![provider],
            ..StoredGatewayConfig::default()
        },
    )
    .unwrap();

    let desktop_root = directory.path().join("desktop");
    let args = [
        "connect",
        "claude-desktop",
        "--config-root",
        desktop_root.to_str().unwrap(),
    ];
    let mut command = common::tokio_cli(directory.path());
    command
        .kill_on_drop(true)
        .args(args)
        .env("CODEX_GATEWAY_CONFIG", &config_path)
        .env("CODEX_HOME", &codex_home);
    let output = run_cli(command, &args, directory.path()).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let profile: Value = serde_json::from_slice(
        &fs::read(
            desktop_root.join("Claude-3p/configLibrary/be16e7b5-9352-4cca-a197-32a6e608d930.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let anchors = profile["inferenceModels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| {
            let label = model["labelOverride"].as_str().unwrap();
            let label = label.split(" - ").next().unwrap().to_owned();
            (label, model["behavesAs"].clone())
        })
        .collect::<BTreeMap<_, _>>();
    let expected = models
        .iter()
        .map(|(id, _, anchor)| {
            (
                (*id).to_owned(),
                anchor.map_or(Value::Null, |anchor| json!(anchor)),
            )
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(anchors, expected);
}

async fn run_cli(mut command: Command, args: &[&str], directory: &Path) -> Output {
    // Descendant gateways can keep inherited Windows pipe handles open.
    // Files let us wait for the CLI's exit independently of gateway lifetime.
    let stdout = directory.join("cli.stdout");
    let stderr = directory.join("cli.stderr");
    command
        .stdin(Stdio::null())
        .stdout(fs::File::create(&stdout).unwrap())
        .stderr(fs::File::create(&stderr).unwrap());
    let status = tokio::time::timeout(std::time::Duration::from_secs(60), command.status())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "CLI command timed out: {args:?}: {}",
                fs::read_to_string(&stderr).unwrap()
            )
        })
        .unwrap();
    Output {
        status,
        stdout: fs::read(stdout).unwrap(),
        stderr: fs::read(stderr).unwrap(),
    }
}
