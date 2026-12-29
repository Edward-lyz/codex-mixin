//! End-to-end Alma integration contract tests driven through the real CLI
//! against isolated loopback Alma API fixtures.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use codex_mixin::clients::frameworks;
use serde_json::{Value, json};
use tokio::net::TcpListener;

mod common;

const OWNED_ID: &str = "mxwrltxbfqvy2x3vvzi";
const OWNED_NAME: &str = "codex-mixin-fixture";
const GATEWAY_BASE: &str = "http://127.0.0.1:8787/v1";

struct FakeAlmaState {
    providers: Vec<Value>,
    settings: Value,
    settings_puts: usize,
    deleted_providers: Vec<String>,
    repurpose_on_settings_get: Option<(String, Option<String>)>,
    fail_next_delete: bool,
}

struct FakeAlmaServer {
    endpoint: String,
    state: Arc<Mutex<FakeAlmaState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for FakeAlmaServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_fake_alma(providers: Vec<Value>, settings: Value) -> FakeAlmaServer {
    let state = Arc::new(Mutex::new(FakeAlmaState {
        providers,
        settings,
        settings_puts: 0,
        deleted_providers: Vec::new(),
        repurpose_on_settings_get: None,
        fail_next_delete: false,
    }));
    let app = Router::new()
        .route("/api/providers", get(get_providers))
        .route("/api/providers/{id}", delete(delete_provider))
        .route("/api/settings", get(get_settings).put(put_settings))
        .with_state(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    FakeAlmaServer {
        endpoint: format!("http://{addr}"),
        state,
        handle,
    }
}

async fn get_providers(State(state): State<Arc<Mutex<FakeAlmaState>>>) -> Json<Value> {
    let providers = state.lock().unwrap().providers.clone();
    Json(Value::Array(providers))
}

async fn delete_provider(
    State(state): State<Arc<Mutex<FakeAlmaState>>>,
    AxumPath(id): AxumPath<String>,
) -> StatusCode {
    let mut guard = state.lock().unwrap();
    if guard.fail_next_delete {
        guard.fail_next_delete = false;
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    guard.deleted_providers.push(id.clone());
    guard
        .providers
        .retain(|provider| provider["id"].as_str() != Some(id.as_str()));
    StatusCode::OK
}

async fn get_settings(State(state): State<Arc<Mutex<FakeAlmaState>>>) -> Json<Value> {
    let mut guard = state.lock().unwrap();
    if let Some((new_base, new_default)) = guard.repurpose_on_settings_get.take() {
        if let Some(provider) = guard
            .providers
            .iter_mut()
            .find(|provider| provider["id"].as_str() == Some(OWNED_ID))
        {
            provider["baseURL"] = json!(new_base);
            provider["models"] = json!(["custom-model"]);
        }
        if let Some(model) = new_default {
            guard.settings["chat"]["defaultModel"] = json!(model);
        }
    }
    Json(guard.settings.clone())
}

async fn put_settings(
    State(state): State<Arc<Mutex<FakeAlmaState>>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let mut guard = state.lock().unwrap();
    guard.settings_puts += 1;
    guard.settings = body.clone();
    Json(body)
}

fn owned_provider(models: &[&str], base_url: &str, name: &str, enabled: bool) -> Value {
    json!({
        "id": OWNED_ID,
        "name": name,
        "type": "openai",
        "baseURL": base_url,
        "enabled": enabled,
        "models": models
    })
}

fn unrelated_provider() -> Value {
    json!({
        "id": "openai",
        "name": "OpenAI",
        "type": "openai",
        "baseURL": "https://api.example.invalid/v1",
        "enabled": true,
        "models": ["prior", "other-model"]
    })
}

fn write_manifest(root: &Path, endpoint: &str, phase: &str) -> std::path::PathBuf {
    let manifest = frameworks::manifest_path("alma", root).unwrap();
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    fs::write(
        &manifest,
        json!({
            "kind": "alma",
            "phase": phase,
            "endpoint": endpoint,
            "name": OWNED_NAME,
            "provider_id": OWNED_ID,
            "base": GATEWAY_BASE,
            "before_chat": {"defaultModel": "openai:prior", "temperature": 0.7},
            "had_chat": true,
            "had_default": true,
            "before_default": "openai:prior",
            "after_default": format!("{OWNED_ID}:model-a"),
            "models": ["model-a", "model-b"]
        })
        .to_string(),
    )
    .unwrap();
    manifest
}

async fn alma_integration(root: &Path) -> Value {
    let output = common::tokio_cli(root)
        .args(["--no-tui", "--json-errors", "agent", "list", "--json"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "agent list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listing: Value = serde_json::from_slice(&output.stdout).unwrap();
    listing["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["id"] == "alma")
        .expect("Alma must be listed")["integration"]
        .clone()
}

async fn disconnect_alma(root: &Path) -> std::process::Output {
    common::tokio_cli(root)
        .args(["--no-tui", "--json-errors", "agent", "disconnect", "alma"])
        .output()
        .await
        .unwrap()
}

#[test]
fn unreachable_alma_reports_an_actionable_error_without_transport_details() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let manifest = frameworks::manifest_path("alma", &root).unwrap();
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    fs::write(
        &manifest,
        json!({
            "kind": "alma",
            "phase": "managed",
            "endpoint": format!("http://127.0.0.1:{port}"),
            "name": "codex-mixin-fixture",
            "provider_id": "provider",
            "base": "http://127.0.0.1:8787/v1",
            "models": ["model"],
            "after_default": "provider:model"
        })
        .to_string(),
    )
    .unwrap();

    let output = common::cli(&root)
        .args(["--no-tui", "--json-errors", "agent", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "agent list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listing: Value = serde_json::from_slice(&output.stdout).unwrap();
    let alma = listing["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["id"] == "alma")
        .expect("Alma must be listed");
    assert_eq!(alma["integration"]["state"], "error");
    let error = alma["integration"]["error"].as_str().unwrap();
    assert!(
        error.contains("Alma is not running"),
        "expected an actionable message, got: {error}"
    );
    for detail in [
        "error sending request",
        "client error",
        "tcp connect",
        "Connection refused",
        "os error",
    ] {
        assert!(
            !error.contains(detail),
            "transport detail leaked into the integration error: {error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_alma_default_model_stays_managed_and_disconnect_preserves_other_provider() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![
            owned_provider(&["model-a", "model-b"], GATEWAY_BASE, OWNED_NAME, true),
            unrelated_provider(),
        ],
        json!({
            "chat": {
                "defaultModel": "antigravity-acp:gemini-4-neon",
                "temperature": 0.7
            },
            "memory": {
                "toolModel": "openai:other-model"
            }
        }),
    )
    .await;
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let integration = alma_integration(&root).await;
    assert_eq!(integration["state"], "managed", "got: {integration}");
    assert!(integration["error"].is_null(), "got: {integration}");

    let disconnected = disconnect_alma(&root).await;
    assert!(
        disconnected.status.success(),
        "disconnect failed: {}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!manifest.exists(), "disconnect must clear Alma record");
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert_eq!(state.deleted_providers, vec![OWNED_ID]);
    assert_eq!(state.providers.len(), 1);
    assert_eq!(state.providers[0]["id"], "openai");
    assert_eq!(
        state.settings_puts, 0,
        "disconnect must not overwrite a user-selected model on another provider"
    );
    assert_eq!(
        state.settings["chat"]["defaultModel"],
        "antigravity-acp:gemini-4-neon"
    );
    assert_eq!(state.settings["memory"]["toolModel"], "openai:other-model");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_restores_prior_default_when_switched_to_another_owned_model() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![
            owned_provider(&["model-a", "model-b"], GATEWAY_BASE, OWNED_NAME, true),
            unrelated_provider(),
        ],
        json!({
            "chat": {
                "defaultModel": format!("{OWNED_ID}:model-b"),
                "temperature": 0.7
            },
            "memory": {
                "toolModel": "openai:other-model"
            }
        }),
    )
    .await;
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let integration = alma_integration(&root).await;
    assert_eq!(integration["state"], "managed", "got: {integration}");

    let disconnected = disconnect_alma(&root).await;
    assert!(
        disconnected.status.success(),
        "disconnect failed: {}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!manifest.exists());
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert_eq!(state.deleted_providers, vec![OWNED_ID]);
    assert_eq!(state.settings_puts, 1);
    assert_eq!(state.settings["chat"]["defaultModel"], "openai:prior");
    assert_eq!(state.settings["chat"]["temperature"], 0.7);
    assert_eq!(state.settings["memory"]["toolModel"], "openai:other-model");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edited_owned_provider_reports_drift_and_allows_clean_disconnect() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![
            owned_provider(&["model-a"], GATEWAY_BASE, "Renamed in Alma", false),
            unrelated_provider(),
        ],
        json!({
            "chat": {
                "defaultModel": "antigravity-acp:gemini-4-neon"
            }
        }),
    )
    .await;
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let integration = alma_integration(&root).await;
    assert_eq!(integration["state"], "drift", "got: {integration}");
    let error = integration["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("edited in Alma") && error.contains("disconnect"),
        "expected actionable drift error, got: {error}"
    );

    let disconnected = disconnect_alma(&root).await;
    assert!(
        disconnected.status.success(),
        "disconnect after owned provider edits failed: {}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!manifest.exists());
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert_eq!(state.deleted_providers, vec![OWNED_ID]);
    assert_eq!(state.providers.len(), 1);
    assert_eq!(state.providers[0]["id"], "openai");
    assert_eq!(state.settings_puts, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repurposed_owned_provider_endpoint_is_preserved_on_disconnect() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![
            owned_provider(
                &["custom-model"],
                "https://third-party.invalid/v1",
                OWNED_NAME,
                true,
            ),
            unrelated_provider(),
        ],
        json!({
            "chat": {
                "defaultModel": format!("{OWNED_ID}:custom-model")
            }
        }),
    )
    .await;
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let integration = alma_integration(&root).await;
    assert_eq!(integration["state"], "drift", "got: {integration}");
    let error = integration["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("endpoint or type") && error.contains("leaves the edited provider in place"),
        "expected actionable endpoint drift error, got: {error}"
    );

    let disconnected = disconnect_alma(&root).await;
    assert!(
        disconnected.status.success(),
        "disconnect with repurposed endpoint failed: {}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!manifest.exists());
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert!(
        state.deleted_providers.is_empty(),
        "disconnect must not delete a provider repointed to another endpoint"
    );
    assert_eq!(state.providers.len(), 2);
    assert_eq!(state.settings_puts, 0);
    assert_eq!(
        state.settings["chat"]["defaultModel"],
        format!("{OWNED_ID}:custom-model")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_owned_provider_allows_disconnect_and_restores_dangling_default() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![unrelated_provider()],
        json!({
            "chat": {
                "defaultModel": format!("{OWNED_ID}:model-b")
            }
        }),
    )
    .await;
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let integration = alma_integration(&root).await;
    assert_eq!(integration["state"], "drift", "got: {integration}");
    assert!(
        integration["error"]
            .as_str()
            .unwrap_or_default()
            .contains("missing from Alma"),
        "got: {integration}"
    );

    let disconnected = disconnect_alma(&root).await;
    assert!(
        disconnected.status.success(),
        "disconnect with missing provider failed: {}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!manifest.exists());
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert!(state.deleted_providers.is_empty());
    assert_eq!(state.settings_puts, 1);
    assert_eq!(state.settings["chat"]["defaultModel"], "openai:prior");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicting_provider_identity_fails_closed_on_disconnect() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![json!({
            "id": "different-user-provider-id",
            "name": OWNED_NAME,
            "type": "openai",
            "baseURL": GATEWAY_BASE,
            "enabled": true,
            "models": ["model-a", "model-b"]
        })],
        json!({
            "chat": {
                "defaultModel": "openai:prior"
            }
        }),
    )
    .await;
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let integration = alma_integration(&root).await;
    assert_eq!(integration["state"], "error", "got: {integration}");

    let disconnected = disconnect_alma(&root).await;
    assert!(
        !disconnected.status.success(),
        "disconnect must fail closed when another provider took the managed name"
    );
    assert!(manifest.exists());
    let state = server.state.lock().unwrap();
    assert!(state.deleted_providers.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_disconnect_reports_pending_and_resumes_cleanly() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![
            owned_provider(&["model-a", "model-b"], GATEWAY_BASE, OWNED_NAME, true),
            unrelated_provider(),
        ],
        json!({
            "chat": {
                "defaultModel": "openai:prior"
            }
        }),
    )
    .await;
    let manifest = write_manifest(&root, &server.endpoint, "removing");

    let integration = alma_integration(&root).await;
    assert_eq!(integration["state"], "pending", "got: {integration}");
    assert!(
        integration["error"]
            .as_str()
            .unwrap_or_default()
            .contains("disconnect was interrupted"),
        "got: {integration}"
    );

    let disconnected = disconnect_alma(&root).await;
    assert!(
        disconnected.status.success(),
        "resuming interrupted disconnect failed: {}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!manifest.exists());
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert_eq!(state.deleted_providers, vec![OWNED_ID]);
    assert_eq!(state.settings_puts, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_preserves_provider_repurposed_after_initial_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![
            owned_provider(&["model-a", "model-b"], GATEWAY_BASE, OWNED_NAME, true),
            unrelated_provider(),
        ],
        json!({
            "chat": {
                "defaultModel": "antigravity-acp:gemini-4-neon"
            }
        }),
    )
    .await;
    server.state.lock().unwrap().repurpose_on_settings_get =
        Some(("https://third-party.invalid/v1".into(), None));
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let disconnected = disconnect_alma(&root).await;
    assert!(
        disconnected.status.success(),
        "disconnect after concurrent repurpose failed: {}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!manifest.exists());
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert!(
        state.deleted_providers.is_empty(),
        "disconnect must re-verify ownership before DELETE and preserve repurposed provider"
    );
    assert_eq!(state.providers.len(), 2);
    assert_eq!(state.settings_puts, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_clears_default_when_prior_provider_no_longer_exists() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![owned_provider(
            &["model-a", "model-b"],
            GATEWAY_BASE,
            OWNED_NAME,
            true,
        )],
        json!({
            "chat": {
                "defaultModel": format!("{OWNED_ID}:model-b"),
                "temperature": 0.7
            },
            "memory": {
                "toolModel": "openai:other-model"
            }
        }),
    )
    .await;
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let disconnected = disconnect_alma(&root).await;
    assert!(
        disconnected.status.success(),
        "disconnect when prior default provider is gone failed: {}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!manifest.exists());
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert_eq!(state.deleted_providers, vec![OWNED_ID]);
    assert_eq!(state.settings_puts, 1);
    assert!(
        state.settings["chat"].get("defaultModel").is_none(),
        "disconnect must clear chat.defaultModel instead of restoring a deleted provider: {}",
        state.settings
    );
    assert_eq!(state.settings["chat"]["temperature"], 0.7);
    assert_eq!(state.settings["memory"]["toolModel"], "openai:other-model");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_failure_without_default_restore_enters_pending_and_retries_cleanly() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![
            owned_provider(&["model-a", "model-b"], GATEWAY_BASE, OWNED_NAME, true),
            unrelated_provider(),
        ],
        json!({
            "chat": {
                "defaultModel": "antigravity-acp:gemini-4-neon"
            }
        }),
    )
    .await;
    server.state.lock().unwrap().fail_next_delete = true;
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let first_attempt = disconnect_alma(&root).await;
    assert!(
        !first_attempt.status.success(),
        "first disconnect must fail when DELETE returns 503"
    );
    assert!(manifest.exists());

    let integration = alma_integration(&root).await;
    assert_eq!(
        integration["state"], "pending",
        "failed DELETE without settings restore must report pending, got: {integration}"
    );

    let second_attempt = disconnect_alma(&root).await;
    assert!(
        second_attempt.status.success(),
        "retry disconnect failed: {}",
        String::from_utf8_lossy(&second_attempt.stderr)
    );
    assert!(!manifest.exists());
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert_eq!(state.deleted_providers, vec![OWNED_ID]);
    assert_eq!(state.settings_puts, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_preserves_selected_model_when_provider_repurposed_before_settings() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![
            owned_provider(&["model-a", "model-b"], GATEWAY_BASE, OWNED_NAME, true),
            unrelated_provider(),
        ],
        json!({
            "chat": {
                "defaultModel": format!("{OWNED_ID}:model-b"),
                "temperature": 0.7
            }
        }),
    )
    .await;
    let repurposed_model = format!("{OWNED_ID}:custom-model");
    server.state.lock().unwrap().repurpose_on_settings_get = Some((
        "https://third-party.invalid/v1".into(),
        Some(repurposed_model.clone()),
    ));
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let disconnected = disconnect_alma(&root).await;
    assert!(
        disconnected.status.success(),
        "disconnect after concurrent repurpose + model switch failed: {}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!manifest.exists());
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert!(
        state.deleted_providers.is_empty(),
        "disconnect must preserve the repurposed provider"
    );
    assert_eq!(
        state.settings_puts, 0,
        "disconnect must re-verify ownership after reading settings and not overwrite the newly selected model"
    );
    assert_eq!(state.settings["chat"]["defaultModel"], repurposed_model);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_clears_default_when_prior_model_removed_from_known_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![
            owned_provider(&["model-a", "model-b"], GATEWAY_BASE, OWNED_NAME, true),
            json!({
                "id": "openai",
                "name": "OpenAI",
                "type": "openai",
                "baseURL": "https://api.example.invalid/v1",
                "enabled": true,
                "models": ["new-prior"]
            }),
        ],
        json!({
            "chat": {
                "defaultModel": format!("{OWNED_ID}:model-b"),
                "temperature": 0.7
            },
            "memory": {
                "toolModel": "openai:new-prior"
            }
        }),
    )
    .await;
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let disconnected = disconnect_alma(&root).await;
    assert!(
        disconnected.status.success(),
        "disconnect when prior model was removed failed: {}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!manifest.exists());
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert_eq!(state.deleted_providers, vec![OWNED_ID]);
    assert_eq!(state.settings_puts, 1);
    assert!(
        state.settings["chat"].get("defaultModel").is_none(),
        "disconnect must clear chat.defaultModel when prior provider catalog confirms the old model is gone: {}",
        state.settings
    );
    assert_eq!(state.settings["chat"]["temperature"], 0.7);
    assert_eq!(state.settings["memory"]["toolModel"], "openai:new-prior");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_restores_prior_default_when_prior_provider_catalog_is_unknown() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = spawn_fake_alma(
        vec![
            owned_provider(&["model-a", "model-b"], GATEWAY_BASE, OWNED_NAME, true),
            json!({
                "id": "openai",
                "name": "OpenAI",
                "type": "openai",
                "baseURL": "https://api.example.invalid/v1",
                "enabled": true,
                "models": []
            }),
        ],
        json!({
            "chat": {
                "defaultModel": format!("{OWNED_ID}:model-b"),
                "temperature": 0.7
            }
        }),
    )
    .await;
    let manifest = write_manifest(&root, &server.endpoint, "managed");

    let disconnected = disconnect_alma(&root).await;
    assert!(
        disconnected.status.success(),
        "disconnect with unknown prior catalog failed: {}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!manifest.exists());
    assert_eq!(alma_integration(&root).await["state"], "unmanaged");

    let state = server.state.lock().unwrap();
    assert_eq!(state.deleted_providers, vec![OWNED_ID]);
    assert_eq!(state.settings_puts, 1);
    assert_eq!(state.settings["chat"]["defaultModel"], "openai:prior");
}
