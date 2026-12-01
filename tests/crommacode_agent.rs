//! CrommaCode keeps all model providers in one native JSON store. These tests
//! verify the CLI manages only its fixed account, including recovery when the
//! user changes unrelated accounts while connected.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use codex_mixin::clients::frameworks;
use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::{ProviderModel, ProviderModelSource, ProviderPreset};
use serde_json::{Value, json};
use wait_timeout::ChildExt;

mod common;

const ACCOUNT_ID: &str = "codex-mixin-crommacode";

fn original_store() -> String {
    r#"{
  "version": 3,
  "accounts": [
    {
      "id": "user-account",
      "name": "User account",
      "spec_id": null,
      "auth": "none",
      "runtimes": {},
      "enabled": true,
      "sort_order": 1,
      "updated_at": 1
    }
  ],
  "bindings": {
    "claude-code": "user-account"
  },
  "updated_at": 1
}
"#
    .to_owned()
}

fn configure_gateway(root: &Path) {
    let mut provider = ProviderPreset::Custom.create("fixture", "fixture-upstream-key");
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

fn framework_manifest(root: &Path) -> PathBuf {
    frameworks::manifest_path("crommacode", root).unwrap()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn assert_state(manifest: &Path, expected: &str) {
    let status = frameworks::status("crommacode", manifest).unwrap();
    assert_eq!(status.state, expected, "unexpected status: {status:?}");
}

struct ServiceGuard<'a> {
    root: &'a Path,
    bees_home: &'a Path,
}

impl Drop for ServiceGuard<'_> {
    fn drop(&mut self) {
        let mut command = common::cli(self.root);
        let mut child = command
            .env("BEES_HOME", self.bees_home)
            .args(["service", "stop", "--force"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start isolated gateway cleanup");
        let stopped = child
            .wait_timeout(Duration::from_secs(15))
            .expect("wait for isolated gateway cleanup")
            .is_some_and(|status| status.success());
        if !stopped {
            let _ = child.kill();
            let _ = child.wait();
            assert!(
                std::thread::panicking(),
                "failed to stop the isolated gateway"
            );
        }
    }
}

async fn run_cli(root: &Path, bees_home: &Path, arguments: &[&str]) -> Output {
    let stdout = root.join("cli.stdout");
    let stderr = root.join("cli.stderr");
    let mut command = common::tokio_cli(root);
    command
        .env("BEES_HOME", bees_home)
        .args(["--no-tui", "--json-errors"])
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(fs::File::create(&stdout).unwrap())
        .stderr(fs::File::create(&stderr).unwrap());
    let status = tokio::time::timeout(Duration::from_secs(90), command.status())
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

fn managed_account(store: &Value) -> &Value {
    store["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["id"] == ACCOUNT_ID)
        .expect("managed CrommaCode account")
}

#[tokio::test]
async fn cli_manages_crommacode_without_touching_unrelated_provider_state() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let root = root.as_path();
    let bees_home = root.join("bees");
    let store_path = bees_home.join("model-providers.json");
    fs::create_dir_all(&bees_home).unwrap();
    let original = original_store();
    fs::write(&store_path, &original).unwrap();
    configure_gateway(root);
    let manifest = framework_manifest(root);
    let _guard = ServiceGuard {
        root,
        bees_home: &bees_home,
    };

    let listed = run_cli(root, &bees_home, &["agent", "list", "--json"]).await;
    assert_success(&listed, "agent list");
    let listing: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let row = listing["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["id"] == "crommacode")
        .expect("CrommaCode must be present in the native agent catalog");
    assert_eq!(row["name"], "CrommaCode");
    assert_eq!(row["integration"]["state"], "unmanaged");

    let connected = run_cli(root, &bees_home, &["agent", "connect", "crommacode"]).await;
    assert_success(&connected, "first CrommaCode connect");
    assert_state(&manifest, "managed");
    let first_applied = fs::read(&store_path).unwrap();
    let first_store = read_json(&store_path);
    let expected_account = managed_account(&first_store).clone();
    let runtime = &expected_account["runtimes"]["claude-code"];
    assert_eq!(runtime["protocol"], "anthropic-messages");
    assert_eq!(runtime["request_path"], "/messages");
    assert_eq!(runtime["models"][0]["id"], "fixture-model-fixture");
    assert_eq!(expected_account["auth"], "none");

    std::thread::sleep(Duration::from_secs(2));
    let repeated = run_cli(root, &bees_home, &["agent", "connect", "crommacode"]).await;
    assert_success(&repeated, "repeated CrommaCode connect");
    assert_eq!(
        fs::read(&store_path).unwrap(),
        first_applied,
        "an idempotent connect must not rewrite the native store"
    );

    let mut concurrent = first_store.clone();
    concurrent["accounts"].as_array_mut().unwrap().push(json!({
        "id": "user-account-2",
        "name": "Second user account",
        "spec_id": null,
        "auth": "none",
        "runtimes": {},
        "enabled": true,
        "sort_order": 2,
        "updated_at": 2
    }));
    concurrent["bindings"]["claude-code"] = json!("user-account-2");
    fs::write(&store_path, serde_json::to_vec_pretty(&concurrent).unwrap()).unwrap();
    assert_state(&manifest, "managed");

    let mut drift = concurrent.clone();
    drift["accounts"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|account| account["id"] == ACCOUNT_ID)
        .unwrap()["name"] = json!("Edited in CrommaCode");
    fs::write(&store_path, serde_json::to_vec_pretty(&drift).unwrap()).unwrap();
    assert_state(&manifest, "drift");
    let drift_bytes = fs::read(&store_path).unwrap();
    let refused = run_cli(root, &bees_home, &["agent", "disconnect", "crommacode"]).await;
    assert!(
        !refused.status.success(),
        "disconnect must refuse an edited managed account"
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("refusing to remove"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(
        fs::read(&store_path).unwrap(),
        drift_bytes,
        "a refused disconnect must not modify the store"
    );

    fs::write(&store_path, serde_json::to_vec_pretty(&concurrent).unwrap()).unwrap();
    assert_state(&manifest, "managed");
    let disconnected = run_cli(root, &bees_home, &["agent", "disconnect", "crommacode"]).await;
    assert_success(&disconnected, "CrommaCode disconnect with concurrent edits");
    assert_state(&manifest, "unmanaged");
    let preserved = read_json(&store_path);
    assert!(
        preserved["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|account| account["id"] != ACCOUNT_ID)
    );
    assert!(
        preserved["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|account| account["id"] == "user-account-2")
    );
    assert_eq!(preserved["bindings"]["claude-code"], "user-account-2");

    fs::write(&store_path, &original).unwrap();
    let connected = run_cli(root, &bees_home, &["agent", "connect", "crommacode"]).await;
    assert_success(&connected, "second CrommaCode connect");
    let disconnected = run_cli(root, &bees_home, &["agent", "disconnect", "crommacode"]).await;
    assert_success(&disconnected, "second CrommaCode disconnect");
    assert_eq!(
        fs::read(&store_path).unwrap(),
        original.as_bytes(),
        "disconnect must restore untouched original bytes"
    );

    let corrupt = b"{\n";
    fs::write(&store_path, corrupt).unwrap();
    let failed = run_cli(root, &bees_home, &["agent", "connect", "crommacode"]).await;
    assert!(
        !failed.status.success(),
        "connect must fail closed for malformed JSON"
    );
    assert_eq!(
        fs::read(&store_path).unwrap(),
        corrupt,
        "malformed provider JSON must never be overwritten"
    );

    let unsupported = original_store().replace("\"version\": 3", "\"version\": 2");
    fs::write(&store_path, &unsupported).unwrap();
    let failed = run_cli(root, &bees_home, &["agent", "connect", "crommacode"]).await;
    assert!(
        !failed.status.success(),
        "connect must fail closed for unsupported store versions"
    );
    assert_eq!(
        fs::read(&store_path).unwrap(),
        unsupported.as_bytes(),
        "an unsupported provider store must never be overwritten"
    );
}

#[test]
fn manifest_ships_a_crommacode_icon() {
    let manifest: Value =
        serde_json::from_slice(&fs::read("desktop/assets/agents/manifest.json").unwrap()).unwrap();
    let entry = &manifest["crommacode"];
    assert_eq!(entry["file"], "crommacode.png");
    assert_eq!(entry["template"], false);
    assert!(
        Path::new("desktop/assets/agents/crommacode.png").is_file(),
        "CrommaCode icon is missing"
    );
}
