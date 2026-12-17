//! FreeHand keeps its settings in `~/.freehand/config.json` and copies the
//! active connection into `connections[active_connection]` whenever it saves, so
//! Mixin has to live in a profile of its own and undo every field it touched.
//! These tests drive the real CLI against an isolated `FREEHAND_HOME` and pin the
//! connect/disconnect contract, including that the user's own profiles, unrelated
//! keys, and no credential ever leak into the file.

use std::fs;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::{ProviderModel, ProviderModelSource, ProviderPreset};
use serde_json::{Value, json};
use wait_timeout::ChildExt;

mod common;

const KEY_ENV: &str = "CODEX_MIXIN_FREEHAND_API_KEY";

fn original_config() -> &'static str {
    r#"{
  "model": "user-model",
  "context_window": 128000,
  "provider": "openai-responses",
  "gateway": {
    "api_base": "https://user-proxy.invalid/v1",
    "api_key_env": "USER_PROXY_KEY",
    "anthropic_api_base": "https://user-anthropic.invalid"
  },
  "active_connection": "mine",
  "connections": {
    "mine": { "name": "Mine", "config": { "model": "user-model" } }
  },
  "mcp_servers": { "keep-me": { "command": "echo" } }
}
"#
}

fn configure_gateway(root: &Path) {
    let mut provider = ProviderPreset::Custom.create("fhup", "fixture-upstream-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["fixture-model".to_owned()];
    provider.cached_models = vec![ProviderModel {
        id: "fixture-model".to_owned(),
        display_name: Some("Fixture Model".to_owned()),
        context_window: Some(200_000),
        max_output_tokens: Some(8_192),
        supports_image: Some(true),
        ..Default::default()
    }];
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            gateway_bind: Some("127.0.0.1:0".to_owned()),
            providers: vec![provider],
            official_selected_models: Some(Vec::new()),
            ..Default::default()
        },
    )
    .unwrap();
}

async fn run_cli(root: &Path, freehand_home: &Path, arguments: &[&str]) -> Output {
    let stdout = root.join("cli.stdout");
    let stderr = root.join("cli.stderr");
    let mut command = common::tokio_cli(root);
    command
        .env("FREEHAND_HOME", freehand_home)
        .args(["--no-tui", "--json-errors"])
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(fs::File::create(&stdout).unwrap())
        .stderr(fs::File::create(&stderr).unwrap());
    let status = tokio::time::timeout(Duration::from_secs(120), command.status())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "CLI command timed out: {arguments:?}: {}",
                fs::read_to_string(&stderr).unwrap_or_default()
            )
        })
        .unwrap();
    Output {
        status,
        stdout: fs::read(stdout).unwrap(),
        stderr: fs::read(stderr).unwrap(),
    }
}

fn assert_success(output: &Output, operation: &str) {
    assert!(
        output.status.success(),
        "{operation} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn integration_state(root: &Path, freehand_home: &Path) -> String {
    let listed = run_cli(root, freehand_home, &["agent", "list", "--json"]).await;
    assert_success(&listed, "agent list");
    let listing: Value = serde_json::from_slice(&listed.stdout).unwrap();
    listing["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["id"] == "freehand")
        .expect("FreeHand must appear in the agent catalog")
        .pointer("/integration/state")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn read_config(home: &Path) -> Value {
    serde_json::from_slice(&fs::read(home.join("config.json")).unwrap()).unwrap()
}

struct ServiceGuard<'a> {
    root: &'a Path,
}

impl Drop for ServiceGuard<'_> {
    fn drop(&mut self) {
        let mut child = common::cli(self.root)
            .args(["--no-tui", "service", "stop", "--force"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start isolated gateway cleanup");
        let stopped = child
            .wait_timeout(Duration::from_secs(20))
            .expect("wait for isolated gateway cleanup")
            .is_some_and(|status| status.success());
        if !stopped {
            let _ = child.kill();
            let _ = child.wait();
            assert!(
                std::thread::panicking(),
                "isolated gateway cleanup must succeed"
            );
        }
    }
}

#[tokio::test]
async fn connect_uses_its_own_profile_and_disconnect_restores_the_users_config() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let root = root.as_path();
    let freehand_home = root.join("freehand");
    fs::create_dir_all(&freehand_home).unwrap();
    let config_path = freehand_home.join("config.json");
    let original = original_config();
    fs::write(&config_path, original).unwrap();
    configure_gateway(root);
    let _guard = ServiceGuard { root };

    assert_eq!(
        integration_state(root, &freehand_home).await,
        "unmanaged",
        "an untouched FreeHand installation must start unmanaged"
    );

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "connect", "freehand"]).await,
        "connect freehand",
    );
    assert_eq!(
        integration_state(root, &freehand_home).await,
        "managed",
        "connect must leave the integration managed"
    );
    let connected = read_config(&freehand_home);
    let gateway_base = connected["gateway"]["api_base"].as_str().unwrap();
    assert!(
        gateway_base.starts_with("http://127.0.0.1:") && gateway_base.ends_with("/v1"),
        "the managed gateway endpoint must be a loopback /v1 base, got {gateway_base}"
    );
    assert_eq!(connected["gateway"]["api_key_env"], KEY_ENV);
    assert_eq!(connected["active_connection"], "codex-mixin");
    assert_eq!(
        connected["model"].as_str().unwrap(),
        connected["connections"]["codex-mixin"]["config"]["model"]
            .as_str()
            .unwrap(),
        "the profile must mirror the top-level model so a FreeHand save keeps it"
    );
    assert_eq!(
        connected["connections"]["codex-mixin"]["config"]["gateway"]["api_base"],
        connected["gateway"]["api_base"],
        "the profile must carry the same gateway so switching back stays on Mixin"
    );
    // FreeHand prefers this override over the managed gateway, so leaving it would
    // send the Mixin key to the user's own Anthropic endpoint.
    assert!(connected["gateway"].get("anthropic_api_base").is_none());
    assert!(
        !connected["context_window"].is_null(),
        "a known context window must be published for FreeHand's context meter"
    );

    // Unrelated user state stays exactly as written.
    assert_eq!(
        connected["connections"]["mine"],
        json!({ "name": "Mine", "config": { "model": "user-model" } })
    );
    assert_eq!(connected["mcp_servers"]["keep-me"]["command"], "echo");
    assert_eq!(connected["provider"], "openai-responses");

    let written = fs::read_to_string(&config_path).unwrap();
    assert!(
        !written.contains("fixture-upstream-key") && !written.contains("Authorization"),
        "credentials must never be written into the agent configuration"
    );

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "connect", "freehand"]).await,
        "repeated connect",
    );
    assert_eq!(
        read_config(&freehand_home),
        connected,
        "connecting twice must not add duplicate keys"
    );

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "disconnect", "freehand"]).await,
        "disconnect freehand",
    );
    assert_eq!(
        fs::read_to_string(&config_path).unwrap(),
        original,
        "disconnect must restore the user's configuration byte-for-byte"
    );
    assert_eq!(
        integration_state(root, &freehand_home).await,
        "unmanaged",
        "disconnect must clear the managed state"
    );
    assert!(
        !root
            .join("framework-integrations")
            .join("freehand.json")
            .exists(),
        "the undo journal must be removed after disconnect"
    );
}

/// FreeHand copies the top-level settings into `connections[active_connection]`
/// every time it saves, so while Mixin is connected the managed profile is
/// rewritten by the agent itself. Disconnect has to tolerate that edit and still
/// take the profile out; the journal marks it free for exactly this reason.
#[tokio::test]
async fn disconnect_succeeds_after_freehand_rewrites_the_managed_profile() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let root = root.as_path();
    let freehand_home = root.join("freehand");
    fs::create_dir_all(&freehand_home).unwrap();
    let config_path = freehand_home.join("config.json");
    let original = original_config();
    fs::write(&config_path, original).unwrap();
    configure_gateway(root);
    let _guard = ServiceGuard { root };

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "connect", "freehand"]).await,
        "connect freehand",
    );

    let mut edited = read_config(&freehand_home);
    let base = edited["gateway"]["api_base"].as_str().unwrap().to_owned();
    edited["connections"]["codex-mixin"]["config"]["model"] = json!("model-a-fhup");
    edited["connections"]["codex-mixin"]["config"]["api_base"] = json!(base);
    fs::write(&config_path, serde_json::to_string_pretty(&edited).unwrap()).unwrap();

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "disconnect", "freehand"]).await,
        "disconnect after the agent rewrote its own managed profile",
    );
    let restored = read_config(&freehand_home);
    assert_eq!(
        restored,
        serde_json::from_str::<Value>(original).unwrap(),
        "a profile Mixin created must be removed even after FreeHand saved it"
    );
    assert_eq!(
        integration_state(root, &freehand_home).await,
        "unmanaged",
        "the integration must not be left in drift after a managed-profile edit"
    );
}

#[tokio::test]
async fn connect_without_an_existing_config_leaves_no_trace_after_disconnect() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let root = root.as_path();
    let freehand_home = root.join("freehand");
    fs::create_dir_all(&freehand_home).unwrap();
    configure_gateway(root);
    let _guard = ServiceGuard { root };
    let config_path = freehand_home.join("config.json");
    assert!(!config_path.exists());

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "connect", "freehand"]).await,
        "connect without a pre-existing config",
    );
    let connected = read_config(&freehand_home);
    assert_eq!(connected["gateway"]["api_key_env"], KEY_ENV);
    assert_eq!(connected["active_connection"], "codex-mixin");

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "disconnect", "freehand"]).await,
        "disconnect a created config",
    );
    assert!(
        !config_path.exists(),
        "a configuration Mixin created must be removed again, not left behind"
    );
}

#[tokio::test]
async fn disconnect_restores_original_model_after_freehand_model_switch() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let root = root.as_path();
    let freehand_home = root.join("freehand");
    fs::create_dir_all(&freehand_home).unwrap();
    let config_path = freehand_home.join("config.json");
    let original = original_config();
    fs::write(&config_path, original).unwrap();
    configure_gateway(root);
    let _guard = ServiceGuard { root };

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "connect", "freehand"]).await,
        "connect freehand",
    );

    let mut edited = read_config(&freehand_home);
    edited["model"] = json!("switched-model-fhup");
    edited["context_window"] = json!(1_000_000);
    edited["connections"]["codex-mixin"]["config"]["model"] = json!("switched-model-fhup");
    edited["connections"]["codex-mixin"]["config"]["context_window"] = json!(1_000_000);
    edited["reasoning_effort"] = json!("high");
    fs::write(&config_path, serde_json::to_string_pretty(&edited).unwrap()).unwrap();

    assert_eq!(
        integration_state(root, &freehand_home).await,
        "managed",
        "switching models inside FreeHand must keep the integration managed"
    );

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "disconnect", "freehand"]).await,
        "disconnect after switching FreeHand model",
    );
    let mut expected: Value = serde_json::from_str(original).unwrap();
    expected["reasoning_effort"] = json!("high");
    assert_eq!(
        read_config(&freehand_home),
        expected,
        "disconnect must restore the original model and context window while keeping unrelated keys"
    );
    assert_eq!(
        integration_state(root, &freehand_home).await,
        "unmanaged",
        "disconnect must clear the managed state"
    );
}

#[tokio::test]
async fn disconnect_clears_journal_when_target_config_directory_was_removed() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let root = root.as_path();
    let freehand_home = root.join("freehand");
    fs::create_dir_all(&freehand_home).unwrap();
    let config_path = freehand_home.join("config.json");
    fs::write(&config_path, original_config()).unwrap();
    configure_gateway(root);
    let _guard = ServiceGuard { root };

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "connect", "freehand"]).await,
        "connect freehand",
    );

    // Simulate uninstalling the agent and wiping its configuration directory.
    fs::remove_dir_all(&freehand_home).unwrap();

    assert_eq!(
        integration_state(root, &freehand_home).await,
        "drift",
        "a deleted managed config must still report drift until disconnected"
    );

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "disconnect", "freehand"]).await,
        "disconnect after target config directory was removed",
    );
    assert!(
        !freehand_home.exists(),
        "disconnect must not recreate a deleted agent configuration directory"
    );
    assert!(
        !root
            .join("framework-integrations")
            .join("freehand.json")
            .exists(),
        "the undo journal must be removed after disconnect"
    );
    assert!(
        !root
            .join("framework-integrations")
            .join("freehand.launch.json")
            .exists(),
        "the managed launch file must be removed after disconnect"
    );
    assert_eq!(
        integration_state(root, &freehand_home).await,
        "unmanaged",
        "disconnect must leave the uninstalled agent unmanaged"
    );
}

#[tokio::test]
async fn disconnect_preserves_user_model_after_switching_back_to_original_connection() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let root = root.as_path();
    let freehand_home = root.join("freehand");
    fs::create_dir_all(&freehand_home).unwrap();
    let config_path = freehand_home.join("config.json");
    let original = original_config();
    fs::write(&config_path, original).unwrap();
    configure_gateway(root);
    let _guard = ServiceGuard { root };

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "connect", "freehand"]).await,
        "connect freehand",
    );

    // User switches FreeHand back to their own connection and updates its model/window.
    let mut switched_back: Value = serde_json::from_str(original).unwrap();
    switched_back["model"] = json!("user-model-b");
    switched_back["context_window"] = json!(256_000);
    switched_back["connections"]["mine"]["config"]["model"] = json!("user-model-b");
    switched_back["connections"]["mine"]["config"]["context_window"] = json!(256_000);
    switched_back["connections"]["codex-mixin"] =
        read_config(&freehand_home)["connections"]["codex-mixin"].clone();
    fs::write(
        &config_path,
        serde_json::to_string_pretty(&switched_back).unwrap(),
    )
    .unwrap();

    assert_eq!(
        integration_state(root, &freehand_home).await,
        "drift",
        "switching back to a user connection must not appear managed"
    );

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "disconnect", "freehand"]).await,
        "disconnect after switching back to user connection",
    );
    let mut expected = switched_back;
    expected["connections"]
        .as_object_mut()
        .unwrap()
        .remove("codex-mixin");
    assert_eq!(
        read_config(&freehand_home),
        expected,
        "disconnect must remove the Mixin profile without overwriting the user connection's model or window"
    );
    assert_eq!(integration_state(root, &freehand_home).await, "unmanaged");
}

#[tokio::test]
async fn disconnect_refuses_ambiguous_model_edit_when_connection_and_gateway_disagree() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let root = root.as_path();
    let freehand_home = root.join("freehand");
    fs::create_dir_all(&freehand_home).unwrap();
    let config_path = freehand_home.join("config.json");
    fs::write(&config_path, original_config()).unwrap();
    configure_gateway(root);
    let _guard = ServiceGuard { root };

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "connect", "freehand"]).await,
        "connect freehand",
    );

    // active_connection points back to `mine`, while gateway still points to Mixin.
    let mut ambiguous = read_config(&freehand_home);
    ambiguous["active_connection"] = json!("mine");
    ambiguous["model"] = json!("ambiguous-model");
    let ambiguous_text = serde_json::to_string_pretty(&ambiguous).unwrap();
    fs::write(&config_path, &ambiguous_text).unwrap();

    let refused = run_cli(root, &freehand_home, &["agent", "disconnect", "freehand"]).await;
    assert!(
        !refused.status.success(),
        "disconnect must fail closed when active_connection and gateway disagree"
    );
    assert_eq!(
        fs::read_to_string(&config_path).unwrap(),
        ambiguous_text,
        "a refused disconnect must leave the config untouched"
    );
}

#[tokio::test]
async fn disconnect_removes_empty_created_config_after_model_switch_and_keeps_user_keys() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let root = root.as_path();
    let freehand_home = root.join("freehand");
    fs::create_dir_all(&freehand_home).unwrap();
    configure_gateway(root);
    let _guard = ServiceGuard { root };
    let config_path = freehand_home.join("config.json");

    // Case 1: no pre-existing config, user only switched models under Mixin -> file must be deleted.
    assert_success(
        &run_cli(root, &freehand_home, &["agent", "connect", "freehand"]).await,
        "connect without pre-existing config",
    );
    let mut switched = read_config(&freehand_home);
    switched["model"] = json!("switched-model-fhup");
    switched["context_window"] = json!(1_000_000);
    switched["connections"]["codex-mixin"]["config"]["model"] = json!("switched-model-fhup");
    fs::write(
        &config_path,
        serde_json::to_string_pretty(&switched).unwrap(),
    )
    .unwrap();

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "disconnect", "freehand"]).await,
        "disconnect created config after model switch",
    );
    assert!(
        !config_path.exists(),
        "an empty config file created by Mixin must be deleted instead of left as {{}}"
    );

    // Case 2: no pre-existing config, user switched models AND added an unrelated key -> keep file with that key.
    assert_success(
        &run_cli(root, &freehand_home, &["agent", "connect", "freehand"]).await,
        "reconnect without pre-existing config",
    );
    let mut with_user_key = read_config(&freehand_home);
    with_user_key["model"] = json!("switched-model-fhup");
    with_user_key["reasoning_effort"] = json!("high");
    fs::write(
        &config_path,
        serde_json::to_string_pretty(&with_user_key).unwrap(),
    )
    .unwrap();

    assert_success(
        &run_cli(root, &freehand_home, &["agent", "disconnect", "freehand"]).await,
        "disconnect created config with added user key",
    );
    assert_eq!(
        read_config(&freehand_home),
        json!({ "reasoning_effort": "high" }),
        "unrelated user keys added after connect must survive disconnect"
    );
}
