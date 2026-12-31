//! Exercise the browser action transport through real isolated CLI children.
use std::process::Stdio;
use std::time::Duration;

use codex_mixin::config::{StoredGatewayConfig, save_stored_config_to_path};
use codex_mixin::provider::ProviderPreset;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

mod common;

/// A panel action spawns a second CLI, which takes several seconds on a loaded
/// Windows runner. This bound only has to catch a genuine hang; the ordering
/// assertion below keeps its own short deadline.
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);

struct Panel {
    child: tokio::process::Child,
    url: String,
    token: String,
    client: reqwest::Client,
    log: std::sync::Arc<std::sync::Mutex<String>>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        if let Some(pid) = self.child.id() {
            let _ = codex_mixin::platform::kill_process_tree(pid);
        }
    }
}

impl Panel {
    async fn start(root: &std::path::Path) -> Self {
        Self::start_with_cli(common::tokio_cli(root)).await
    }

    async fn start_with_cli(mut command: tokio::process::Command) -> Self {
        codex_mixin::platform::isolate_tokio_process_group(&mut command);
        let mut child = command
            .args(["panel", "--bind", "127.0.0.1:0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let (url, token) = tokio::time::timeout(ACTION_TIMEOUT, async {
            while let Some(line) = lines.next_line().await.unwrap() {
                if let Some((url, fragment)) = line
                    .trim()
                    .strip_prefix("open ")
                    .and_then(|line| line.split_once("/#"))
                {
                    return (
                        url.to_owned(),
                        fragment.split_once("token=").unwrap().1.to_owned(),
                    );
                }
            }
            panic!("panel exited before advertising its address");
        })
        .await
        .unwrap();
        // Keep draining stderr: closing the pipe makes later `eprintln!` calls
        // in the panel fail, and the retained lines explain request failures.
        let log = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = std::sync::Arc::clone(&log);
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                let mut sink = sink.lock().unwrap();
                sink.push_str(&line);
                sink.push('\n');
            }
        });
        Self {
            child,
            url,
            token,
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            log,
        }
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}{path}", self.url))
            .bearer_auth(&self.token)
    }

    async fn stream_action(&self, body: Value) -> reqwest::Response {
        self.post("/api/actions/stream")
            .json(&body)
            .send()
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "panel rejected the action stream: {error}\npanel log:\n{}",
                    self.log.lock().unwrap()
                )
            })
    }
}

/// `streamAction` in `panel/assets/app.js` reads these fields directly, so a
/// rename breaks the panel without any Rust type error.
fn assert_stream_contract(output: &str) -> Vec<Value> {
    let events = output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str::<Value>(line)
                .unwrap_or_else(|error| panic!("invalid NDJSON event {line:?}: {error}"))
        })
        .collect::<Vec<_>>();
    for event in &events {
        let kind = event["type"]
            .as_str()
            .unwrap_or_else(|| panic!("stream event without a type: {event}"));
        match kind {
            "step" => assert!(
                event["index"].is_number() && event["total"].is_number(),
                "{event}"
            ),
            "output" => {
                assert!(event["text"].is_string(), "{event}");
                assert!(
                    matches!(event["channel"].as_str(), Some("stdout" | "stderr")),
                    "{event}"
                );
            }
            "heartbeat" => {}
            "result" => assert!(
                event.get("stdout").is_some() && event.get("json").is_some(),
                "{event}"
            ),
            "error" => assert!(event["error"].is_object(), "{event}"),
            other => panic!("unexpected stream event type: {other}"),
        }
    }
    events
}

#[tokio::test]
async fn panel_issues_and_cancels_private_mixin_invitations_without_logging_links() {
    let root = tempfile::tempdir().unwrap();
    let panel = Panel::start(root.path()).await;
    let invite = json!({"action":"remote_invite","params":{
        "name":"test laptop","url":"https://example.invalid/team","limits":{"max_concurrent":2},
        "expires_in_minutes":1440,"max_devices":3
    }});
    let stream = panel.stream_action(invite.clone()).await;
    assert_eq!(stream.status(), reqwest::StatusCode::BAD_REQUEST);

    for (field, invalid) in [("max_devices", 0), ("expires_in_minutes", 525_601)] {
        let mut bad = invite.clone();
        bad["params"][field] = json!(invalid);
        let response = panel.post("/api/actions").json(&bad).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    }

    let issued: Value = panel
        .post("/api/actions")
        .json(&invite)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(issued["stdout"], "");
    assert_eq!(issued["json"]["remaining_devices"], 3);
    let link = issued["json"]["link"].as_str().unwrap();
    assert!(link.starts_with("mixin://example.invalid/team#"));
    let devices = || {
        panel
            .client
            .get(format!("{}/api/keys", panel.url))
            .bearer_auth(&panel.token)
            .send()
    };
    let listed = devices()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!listed.contains(link));
    let listed: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(listed["devices"].as_array().unwrap().len(), 1);
    assert_eq!(listed["devices"][0]["status"], "pending");
    let pending = &listed["devices"][0];
    assert_eq!(pending["max_devices"], 3);
    assert_eq!(pending["paired_devices"], 0);
    assert_eq!(
        pending["expires_at"].as_i64().unwrap() - pending["created_at"].as_i64().unwrap(),
        24 * 60 * 60
    );
    assert_eq!(listed["devices"][0]["limits"]["max_concurrent"], 2);
    assert!(listed["devices"][0].get("digest").is_none());
    let revoke = json!({"action":"remote_revoke","params":{"id":issued["json"]["id"]}});
    panel
        .post("/api/actions")
        .json(&revoke)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let remaining: Value = devices().await.unwrap().json().await.unwrap();
    assert_eq!(remaining["devices"], json!([]));
    assert!(!panel.log.lock().unwrap().contains(link));
    let create = json!({"action":"key_create","params":{"name":"shared","limits":{
        "max_concurrent":1,"budgets":[{"source":"custom","total":100,"percent":20}]
    }}});
    assert_eq!(
        panel.stream_action(create.clone()).await.status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    let result: Value = panel
        .post("/api/actions")
        .json(&create)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["stdout"], "");
    let secret = result["json"]["key"].as_str().unwrap();
    let current: Value = devices().await.unwrap().json().await.unwrap();
    assert_eq!(current["keys"][0]["meters"][0]["limit"], 20);
    assert!(!current.to_string().contains(secret));
    assert!(!panel.log.lock().unwrap().contains(secret));
    panel
        .post("/api/actions")
        .json(&json!({"action":"key_revoke","params":{"id":result["json"]["id"]}}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}

#[tokio::test]
async fn saved_provider_progress_arrives_before_discovery_and_cancel_releases_lock() {
    let root = tempfile::tempdir().unwrap();
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let panel = Panel::start(root.path()).await;
    let response = tokio::time::timeout(
        Duration::from_secs(3),
        panel.stream_action(json!({
            "action": "provider_add",
            "params": {"preset": "baidu-oneapi", "options": {
                "key": "fixture-secret", "quota_username": "fixture-user",
                "base_url": format!("http://{}", upstream.local_addr().unwrap())
            }}
        })),
    )
    .await
    .expect("action must respond before discovery finishes");
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("application/x-ndjson")
    );
    let mut stream = response.bytes_stream();
    let mut output = String::new();
    tokio::time::timeout(ACTION_TIMEOUT, async {
        while !output.contains("provider added: baidu-oneapi") {
            output.push_str(&String::from_utf8_lossy(
                &stream.next().await.unwrap().unwrap(),
            ));
        }
    })
    .await
    .expect("saved state must reach the browser before a slow model lookup");
    let (_connection, _) = tokio::time::timeout(ACTION_TIMEOUT, upstream.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(root.path().join("config.json").exists());
    assert!(!output.contains("fixture-secret"));
    let busy = panel
        .stream_action(json!({"action":"provider_disable", "params":{"id":"baidu-oneapi"}}))
        .await;
    assert_eq!(busy.status(), 409);
    assert_eq!(
        panel
            .post("/api/actions/cancel")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    tokio::time::timeout(ACTION_TIMEOUT, async {
        while let Some(chunk) = stream.next().await {
            output.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
        }
    })
    .await
    .expect("cancel must finish the stream");
    let terminal: Value = serde_json::from_str(output.lines().last().unwrap()).unwrap();
    assert_eq!(terminal["type"], "error");
    assert_eq!(terminal["error"]["code"], "cancelled");
    assert!(terminal["error"]["committed"].is_null());
    let result = panel
        .post("/api/actions")
        .json(&json!({"action":"provider_disable", "params":{"id":"baidu-oneapi"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        result.status(),
        200,
        "cancelled action must release its lock"
    );
}

#[tokio::test]
async fn failed_actions_carry_the_reason_behind_the_localized_text() {
    let root = tempfile::tempdir().unwrap();
    let panel = Panel::start(root.path()).await;
    let response = panel
        .post("/api/actions")
        .json(&json!({"action":"provider_disable", "params":{"id":"missing"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 502);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["reason"], "setup_required");
    let script = reqwest::get(format!("{}/i18n.js", panel.url))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(script.contains("\"setup_required\""));
}

#[tokio::test]
async fn fresh_panel_adds_first_provider_before_gateway_start() {
    let root = tempfile::tempdir().unwrap();
    let config_path = root.path().join("config.json");
    let runtime_path = root.path().join("runtime.json");
    let metadata = root.path().join("metadata.json");
    std::fs::write(&metadata, "{}").unwrap();
    let mut command = common::tokio_cli(root.path());
    command.env("CODEX_GATEWAY_MODEL_METADATA", &metadata);
    let panel = Panel::start_with_cli(command).await;
    let url = format!("{}/api/snapshot", panel.url);
    assert_eq!(panel.client.get(&url).send().await.unwrap().status(), 401);
    let snapshot = async |phase: &str| {
        let response = panel
            .client
            .get(&url)
            .bearer_auth(&panel.token)
            .timeout(ACTION_TIMEOUT)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert_eq!(status, 200, "{phase}: {body}");
        body
    };
    let routes = async || {
        panel
            .client
            .get(format!("{}/api/routes", panel.url))
            .bearer_auth(&panel.token)
            .timeout(ACTION_TIMEOUT)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    // The first visit must expose setup without creating configuration or
    // starting a gateway. An ordinary service start must still fail fast.
    let data = snapshot("fresh volume").await;
    assert_eq!(data["status"]["configured"], false);
    assert_ne!(data["status"]["gateway"], "running");
    assert_eq!(data["providers"], json!([]));
    assert_eq!(data["models"], json!([]));
    assert_eq!(data["usage"], json!([]));
    assert!(
        data["provider_catalog"]["presets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|preset| preset["id"] == "custom")
    );
    assert_eq!(routes().await, json!({"routes": [], "models": []}));
    let startup = tokio::time::timeout(
        ACTION_TIMEOUT,
        common::tokio_cli(root.path())
            .args([
                "--no-tui",
                "service",
                "start",
                "--foreground",
                "--bind",
                "127.0.0.1:0",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!startup.status.success());
    assert!(String::from_utf8_lossy(&startup.stderr).contains("provider configuration is missing"));
    assert!(!config_path.exists());
    assert!(!runtime_path.exists());

    let output = tokio::time::timeout(ACTION_TIMEOUT, async {
        panel
            .stream_action(json!({"action":"provider_add","params":{
                "preset":"custom",
                "options":{
                    "id":"first", "key":"synthetic-first-key",
                    "base_url":"http://127.0.0.1:9", "protocol":"openai_chat",
                    "model":["fixture-model"]
                }
            }}))
            .await
            .text()
            .await
            .unwrap()
    })
    .await
    .unwrap();
    assert!(!output.contains("synthetic-first-key"));
    let terminal = assert_stream_contract(&output).pop().unwrap();
    assert_eq!(terminal["type"], "result", "{output}");
    let mut stored = codex_mixin::config::load_stored_config_from_path(&config_path)
        .unwrap()
        .unwrap();
    assert_eq!(stored.providers[0].id, "first");
    assert_eq!(stored.providers[0].selected_models, ["fixture-model"]);
    // The real first provider commit used the empty volume. Now make the
    // stopped-gateway health probe independent of other tests using the
    // default port: no TCP listener can own port zero. Startup below asks
    // the OS to allocate the actual independent port.
    stored.gateway_bind = Some("127.0.0.1:0".to_owned());
    save_stored_config_to_path(&config_path, &stored).unwrap();
    let configured = snapshot("after first provider commit").await;
    assert_eq!(configured["status"]["configured"], true);
    assert_eq!(configured["status"]["gateway"], "stopped");
    assert_eq!(configured["providers"][0]["id"], "first");
    assert_eq!(configured["gateway_bind"], "127.0.0.1:0");
    assert!(!runtime_path.exists());
    assert_eq!(routes().await["models"][0]["provider_id"], "first");

    // Use a random local port and a foreground child we can reap. The Docker
    // smoke test covers the background startup on the published port.
    let mut gateway = common::Gateway(
        common::tokio_cli(root.path())
            .env("CODEX_GATEWAY_MODEL_METADATA", &metadata)
            .args([
                "--no-tui",
                "service",
                "start",
                "--foreground",
                "--bind",
                "127.0.0.1:0",
            ])
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(ACTION_TIMEOUT, async {
        loop {
            if let Ok(raw) = std::fs::read(&runtime_path)
                && let Ok(data) = serde_json::from_slice::<Value>(&raw)
                && data["pid"].as_u64() == gateway.0.id().map(u64::from)
                && let Some(bind) = data["bind"].as_str()
                && panel
                    .client
                    .get(format!("http://{bind}/healthz"))
                    .timeout(Duration::from_secs(1))
                    .send()
                    .await
                    .is_ok_and(|response| response.status() == 200)
            {
                break;
            }
            assert!(
                gateway.0.try_wait().unwrap().is_none(),
                "gateway exited before startup"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("gateway must start after the first provider is committed");
    let ready = snapshot("after gateway startup").await;
    assert_eq!(ready["status"]["gateway"], "running");
    assert_eq!(ready["status"]["bind"], ready["gateway_bind"]);
    assert!(
        ready["status"]["bind"]
            .as_str()
            .unwrap()
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .port()
            > 0
    );
    assert_eq!(ready["providers"][0]["id"], "first");
    assert_eq!(ready["usage"], json!([]));
}

#[tokio::test]
async fn panel_distinguishes_empty_from_invalid_provider_configuration() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.json");
    let panel = Panel::start(root.path()).await;
    let url = format!("{}/api/snapshot", panel.url);
    save_stored_config_to_path(&path, &StoredGatewayConfig::default()).unwrap();
    let before = std::fs::read(&path).unwrap();
    let empty: Value = panel
        .client
        .get(&url)
        .bearer_auth(&panel.token)
        .timeout(ACTION_TIMEOUT)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty["status"]["configured"], false);
    assert_eq!(empty["providers"], json!([]));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let mut provider = ProviderPreset::Custom.create("duplicate", "fixture-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    let invalid = serde_json::to_vec(&StoredGatewayConfig {
        providers: vec![provider.clone(), provider],
        ..Default::default()
    })
    .unwrap();
    for (contents, diagnostic) in [
        (b"{".as_slice(), "parse "),
        (b"{\xff}".as_slice(), "decode "),
        (invalid.as_slice(), "duplicate provider id: duplicate"),
    ] {
        std::fs::write(&path, contents).unwrap();
        for endpoint in ["snapshot", "routes"] {
            let response = panel
                .client
                .get(format!("{}/api/{endpoint}", panel.url))
                .bearer_auth(&panel.token)
                .timeout(ACTION_TIMEOUT)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 502);
            let body: Value = response.json().await.unwrap();
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(diagnostic),
                "{body}"
            );
            if contents == b"{\xff}" {
                assert_eq!(body["error"]["reason"], "invalid_configuration");
                let detail = body["error"]["diagnostic"].as_str().unwrap();
                assert!(detail.contains("encoding=UTF-8 byte_offset=1"), "{detail}");
                assert!(!detail.contains(&path.display().to_string()));
            }
        }
        assert_eq!(std::fs::read(&path).unwrap(), contents);
    }
}

/// The routing page can keep a draft while the user changes the selection
/// in Providers. Reopening its picker must not require restarting the panel.
#[tokio::test]
async fn route_options_follow_provider_selection_in_the_same_panel() {
    use codex_mixin::provider::{ProviderModel, ProviderModelSource};

    async fn assert_only_option(panel: &Panel, id: &str) {
        let data: Value = panel
            .client
            .get(format!("{}/api/routes", panel.url))
            .bearer_auth(&panel.token)
            .timeout(ACTION_TIMEOUT)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let options = data["models"].as_array().unwrap();
        assert_eq!(options.len(), 1, "{data}");
        assert_eq!(options[0]["provider_id"], "fixture");
        assert_eq!(options[0]["display_name"], "Shared label");
        assert_eq!(options[0]["id"], id);
    }

    let root = tempfile::tempdir().unwrap();
    let mut provider = ProviderPreset::Custom.create("fixture", "fixture-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.cached_models = ["retired", "added"]
        .into_iter()
        .map(|id| ProviderModel {
            id: id.to_owned(),
            display_name: Some("Shared label".to_owned()),
            ..Default::default()
        })
        .collect();
    provider.selected_models = vec!["retired".to_owned()];
    save_stored_config_to_path(
        &root.path().join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();
    let panel = Panel::start(root.path()).await;
    assert_only_option(&panel, "retired-fixture").await;

    let output = panel
        .stream_action(json!({
            "action": "provider_select", "params": {"id": "fixture", "models": ["added"]}
        }))
        .await
        .text()
        .await
        .unwrap();
    let terminal = assert_stream_contract(&output).pop().unwrap();
    assert_eq!(terminal["type"], "result", "{output}");
    assert_eq!(terminal["ok"], true);

    assert_only_option(&panel, "added-fixture").await;
}

/// A normalized PNG already cached by a desktop shell is served unchanged,
/// without DNS or an upstream request. Keep the historical v3 name literal
/// so changing both implementations cannot silently invalidate existing icons.
#[tokio::test]
async fn panel_serves_an_existing_v3_provider_favicon() {
    use base64::Engine as _;

    let root = tempfile::tempdir().unwrap();
    let mut provider = ProviderPreset::Custom.create("icon-fixture", "fixture-key");
    provider.base_url = "https://icons.example.invalid".to_owned();
    provider.website_url = Some("https://icons.example.invalid/about".to_owned());
    save_stored_config_to_path(
        &root.path().join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();
    // A generated, transparent 64x64 RGBA PNG, not a remote image.
    let png = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAYAAACqaXHeAAAAJ0lEQVR42u3BAQ0AAADCoPdPbQ43oAAAAAAAAAAAAAAAAAAAAIB3A0BAAAGveg7oAAAAAElFTkSuQmCC")
        .unwrap();
    let dir = root.path().join("provider-icons");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("v3-4c2758fbe762380b-c879a63bc99c6304-ee5f4ae0.png"),
        &png,
    )
    .unwrap();

    let panel = Panel::start(root.path()).await;
    let response = panel
        .client
        .get(format!("{}/api/provider-favicons/icon-fixture", panel.url))
        .bearer_auth(&panel.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "image/png");
    assert_eq!(response.bytes().await.unwrap().as_ref(), png.as_slice());
}

#[tokio::test]
async fn usage_window_retry_distinguishes_a_failed_read_from_an_empty_window() {
    use axum::{Json, Router, extract::Query, routing::get};
    use std::collections::HashMap;

    let root = tempfile::tempdir().unwrap();
    let mut provider = ProviderPreset::Custom.create("fixture", "fixture-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    save_stored_config_to_path(
        &root.path().join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();
    let panel = Panel::start(root.path()).await;
    let window_url = format!("{}/api/usage?days=7&since_ms=10&until_ms=20", panel.url);
    for suffix in [
        "/api/usage?days=7",
        "/api/usage?days=7&since_ms=10&until_ms=20",
    ] {
        let expired = panel
            .client
            .get(format!("{}{suffix}", panel.url))
            .bearer_auth("expired-panel-fixture")
            .send()
            .await
            .unwrap();
        assert_eq!(expired.status(), 401);
    }
    let read = || {
        panel
            .client
            .get(&window_url)
            .bearer_auth(&panel.token)
            .timeout(ACTION_TIMEOUT)
            .send()
    };
    let unavailable = read().await.unwrap();
    assert_eq!(unavailable.status(), 502);
    let error: Value = unavailable.json().await.unwrap();
    assert!(error["error"]["message"].is_string());
    assert!(error.get("turns").is_none());

    // Keep the panel and the exact same filter. A loopback gateway now
    // answers the two CLI reads, with no replies in the selected window.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bind = listener.local_addr().unwrap();
    // The window narrows turns only. Both reports still need daily
    // samples like the gateway_startup fixture: 100 unreported input tokens,
    // 80 hits, 10 ordinary misses and 10 writes. A hidden sample contributes
    // nothing, while the previous period really measured zero hits.
    let today = chrono::Utc::now().timestamp().div_euclid(86_400);
    let expected_daily = json!([
        {
            "day": today, "provider_id": "fixture", "model_id": "mixed", "request_count": 2,
            "input_tokens": 110, "cache_read_tokens": 80, "cache_creation_tokens": 10,
            "observed_cache_read_tokens": 80, "observed_uncached_input_tokens": 20,
            "cache_hit_percent": 80.0
        },
        {
            "day": today, "provider_id": "fixture", "model_id": "unknown", "request_count": 1,
            "input_tokens": 20, "cache_read_tokens": 80, "observed_cache_read_tokens": 0,
            "observed_uncached_input_tokens": 0, "cache_hit_percent": null
        },
        {
            "day": today, "provider_id": "other", "model_id": "miss", "request_count": 2,
            "input_tokens": 200, "observed_cache_read_tokens": 0,
            "observed_uncached_input_tokens": 200, "cache_hit_percent": 0.0
        },
        {
            "day": today - 1, "provider_id": "fixture", "model_id": "miss", "request_count": 1,
            "input_tokens": 100, "observed_cache_read_tokens": 0,
            "observed_uncached_input_tokens": 100, "cache_hit_percent": 0.0
        }
    ]);
    // The day chart uses individual turns, which carry no daily weights.
    // Hour 0 has 80/200 across providers and 80/100 for fixture alone.
    // The hidden read contributes nothing. Hour 1 has a measured zero.
    let start = today * 86_400_000;
    let turn = |offset: i64,
                provider: &str,
                model: &str,
                input: u64,
                reads: Option<u64>,
                writes: Option<u64>,
                rate: Option<f64>| {
        json!({
            "at_ms": start + offset, "provider_id": provider, "upstream_model_id": model,
            "input_tokens": input, "cache_read_tokens": reads, "cache_creation_tokens": writes,
            "cache_hit_percent": rate, "status": "completed", "estimated_cost_usd": null
        })
    };
    let expected_turns = json!([
        turn(3_600_001, "fixture", "mixed", 100, None, None, None),
        turn(3_600_000, "other", "miss", 100, Some(0), None, Some(0.0)),
        turn(3, "fixture", "unknown", 20, Some(80), None, None),
        turn(2, "other", "miss", 100, Some(0), Some(0), Some(0.0)),
        turn(1, "fixture", "mixed", 10, Some(80), Some(10), Some(80.0))
    ]);
    let (daily, turns) = (expected_daily.clone(), expected_turns.clone());
    let app = Router::new()
        .route("/v1/usage/daily", get(move || async move { Json(daily) }))
        .route(
            "/v1/usage/turns",
            get(
                move |Query(query): Query<HashMap<String, u64>>| async move {
                    if query.get("days") == Some(&1) {
                        return Json(turns);
                    }
                    assert_eq!(query.get("since_ms"), Some(&10));
                    assert_eq!(query.get("until_ms"), Some(&20));
                    Json(json!([]))
                },
            ),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::fs::write(
        root.path().join("runtime.json"),
        json!({"pid":panel.child.id().unwrap(),"bind":bind,"started_at":1}).to_string(),
    )
    .unwrap();
    let retry = read().await.unwrap();
    assert_eq!(retry.status(), 200);
    let report: Value = retry.json().await.unwrap();
    assert_eq!(report["turns"], json!([]));
    assert_eq!(report["daily"], expected_daily);
    let day: Value = panel
        .client
        .get(format!("{}/api/usage?days=1", panel.url))
        .bearer_auth(&panel.token)
        .timeout(ACTION_TIMEOUT)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(day["turns"], expected_turns);
    assert_eq!(day["daily"], expected_daily);
    server.abort();
}

#[tokio::test]
async fn streaming_endpoint_requires_authentication() {
    let root = tempfile::tempdir().unwrap();
    let panel = Panel::start(root.path()).await;
    let response = panel
        .client
        .post(format!("{}/api/actions/stream", panel.url))
        .json(&json!({"action":"provider_disable","params":{"id":"test"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
}

#[cfg(unix)]
#[tokio::test]
async fn headless_ducx_qr_is_streamed_and_login_completes() {
    let root = tempfile::tempdir().unwrap();
    let executable = root.path().join("ducx/home/.baidu-cx/baidu-cx/bin/ducx");
    std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
    // The real DUCX supports pipe output. This controlled launcher exercises
    // the same CLI login path without a network request or real identity.
    std::fs::write(&executable, concat!(
        "#!/bin/sh\n",
        "printf 'Scan this fixture QR\\n\u{2588}\u{2588}  \u{2588}\u{2588}\\n  \u{2588}\u{2588}  \\n'\n",
        "sleep 1\n",
        "mkdir -p \"$HOME/.comate/login-user\"\n",
        "printf 'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJmaXh0dXJlIiwiaWF0IjoxNzg2NjAwMDAwfQ.signature' > \"$HOME/.comate/login-user/fixture\"\n",
    )).unwrap();
    codex_mixin::platform::make_executable(&executable).unwrap();
    let mut provider = ProviderPreset::BaiduOneApi.create("baidu-oneapi", "fixture-key");
    provider.quota_username = Some("fixture-user".to_owned());
    save_stored_config_to_path(
        &root.path().join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();
    let panel = Panel::start(root.path()).await;
    let response = panel
        .stream_action(json!({"action":"provider_update","params":{"id":"baidu-oneapi","options":{"baidu_auth_bridge":"ducx_loopback"}}}))
        .await;
    assert_eq!(response.status(), 200);
    let mut stream = response.bytes_stream();
    let mut output = String::new();
    tokio::time::timeout(ACTION_TIMEOUT, async {
        while let Some(chunk) = stream.next().await {
            output.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
        }
    })
    .await
    .unwrap();
    assert!(
        output.contains("\u{2588}\u{2588}  \u{2588}\u{2588}"),
        "QR output must reach the browser: {output}"
    );
    assert!(!output.contains("interactive terminal"), "{output}");
    let terminal = assert_stream_contract(&output).pop().unwrap();
    assert_eq!(terminal["type"], "result", "{output}");
    assert_eq!(terminal["ok"], true);

    std::fs::remove_file(root.path().join("ducx/home/.comate/login-user/fixture")).unwrap();
    let cli = common::tokio_cli(root.path())
        .args(["--no-tui", "--json-errors", "connect", "ducx", "--json"])
        .env("CODEX_MIXIN_LOGIN_STDIO", "1")
        .output()
        .await
        .unwrap();
    assert!(cli.status.success());
    let result: Value =
        serde_json::from_slice(&cli.stdout).expect("login must preserve JSON stdout");
    assert_eq!(result["executable"], executable.to_str().unwrap());
    assert!(String::from_utf8_lossy(&cli.stderr).contains("Scan this fixture QR"));
}

#[tokio::test]
async fn go_panel_adds_a_key_and_returns_to_it_after_clearing_dashboard_credentials() {
    use axum::{Json, Router, routing::get};
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/zen/go", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/zen/go/v1/models",
            get(|| async { Json(json!({"data":[{"id":"fixture-model"}]})) }),
        )
        .route(
            "/zen/go/v1/usage",
            get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer synthetic-go-key");
                assert!(!headers.contains_key("cookie"));
                Json(json!({"usage":{"weekly":{"status":"ok","percent":25}}}))
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let metadata = root.path().join("models.json");
    std::fs::write(&metadata, "{}").unwrap();
    let mut command = common::tokio_cli(root.path());
    command.env("CODEX_GATEWAY_MODEL_METADATA", metadata);
    let panel = Panel::start_with_cli(command).await;
    let config = root.path().join("config.json");
    for (action, dashboard) in [
        (
            json!({"action":"provider_add","params":{"preset":"opencode-go","options":{
                "key":"synthetic-go-key", "base_url":base
            }}}),
            false,
        ),
        (
            json!({"action":"provider_update","params":{"id":"opencode-go","options":{
                "quota_workspace_id":"wrk_synthetic", "quota_auth_cookie":"synthetic-go-cookie"
            }}}),
            true,
        ),
        (
            json!({"action":"provider_update","params":{"id":"opencode-go","options":{
                "display_name":"Renamed", "clear_quota_workspace_id":true, "clear_quota_auth_cookie":true
            }}}),
            false,
        ),
    ] {
        let rename = action["params"]["options"]["display_name"]
            .as_str()
            .map(str::to_owned);
        let output = tokio::time::timeout(ACTION_TIMEOUT, async {
            panel.stream_action(action).await.text().await.unwrap()
        })
        .await
        .unwrap();
        assert!(!output.contains("synthetic-go-"));
        let terminal = assert_stream_contract(&output).pop().unwrap();
        assert_eq!(terminal["type"], "result", "{output}");
        let stored = codex_mixin::config::load_stored_config_from_path(&config)
            .unwrap()
            .unwrap();
        let provider = stored
            .providers
            .iter()
            .find(|p| p.id == "opencode-go")
            .unwrap();
        if let Some(rename) = rename {
            assert_eq!(provider.display_name, rename);
        }
        assert_eq!(provider.quota_workspace_id.is_some(), dashboard);
        assert_eq!(provider.quota_auth_cookie.is_some(), dashboard);
        if dashboard {
            // Never request a real dashboard, even with synthetic credentials.
            continue;
        }
        let rows: Vec<Value> = panel
            .client
            .get(format!("{}/api/quota?provider=opencode-go", panel.url))
            .bearer_auth(&panel.token)
            .timeout(ACTION_TIMEOUT)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["remaining"], 75.0);
    }
    server.abort();
}

#[tokio::test]
async fn discovery_failure_preserves_committed_stage() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let root = tempfile::tempdir().unwrap();
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = upstream.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let mut request = [0; 4096];
        assert!(socket.read(&mut request).await.unwrap() > 0);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .unwrap();
    });
    let panel = Panel::start(root.path()).await;
    let output = tokio::time::timeout(ACTION_TIMEOUT, async {
        panel.stream_action(json!({"action":"provider_add","params":{"preset":"baidu-oneapi","options":{"key":"fixture-secret","quota_username":"fixture-user","base_url":format!("http://{address}")}}})).await.text().await.unwrap()
    }).await.unwrap();
    server.await.unwrap();
    let terminal = assert_stream_contract(&output).pop().unwrap();
    assert_eq!(terminal["type"], "error");
    assert_eq!(terminal["error"]["committed"], true);
    assert_eq!(terminal["error"]["stage"], "model discovery");
    assert!(root.path().join("config.json").exists());
    assert!(!output.contains("fixture-secret"));
}

#[cfg(unix)]
#[tokio::test]
async fn browser_disconnect_terminates_nested_login_and_releases_lock() {
    let root = tempfile::tempdir().unwrap();
    let executable = root.path().join("ducx/home/.baidu-cx/baidu-cx/bin/ducx");
    std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
    std::fs::write(&executable, "#!/bin/sh\necho $$ > \"$HOME/login.pid\"\nprintf 'waiting-for-fixture-login\\n'\nexec sleep 60\n").unwrap();
    codex_mixin::platform::make_executable(&executable).unwrap();
    let mut provider = ProviderPreset::BaiduOneApi.create("baidu-oneapi", "fixture-key");
    provider.quota_username = Some("fixture-user".to_owned());
    save_stored_config_to_path(
        &root.path().join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();
    let panel = Panel::start(root.path()).await;
    let response = panel
        .stream_action(json!({"action":"provider_update","params":{"id":"baidu-oneapi","options":{"baidu_auth_bridge":"ducx_loopback"}}}))
        .await;
    assert_eq!(response.status(), 200);
    let mut stream = response.bytes_stream();
    let mut output = String::new();
    tokio::time::timeout(ACTION_TIMEOUT, async {
        while !output.contains("waiting-for-fixture-login") {
            output.push_str(&String::from_utf8_lossy(
                &stream.next().await.unwrap().unwrap(),
            ));
        }
    })
    .await
    .unwrap();
    let pid = std::fs::read_to_string(root.path().join("ducx/home/login.pid")).unwrap();
    drop(stream);
    tokio::time::timeout(ACTION_TIMEOUT, async {
        loop {
            let response = panel
                .post("/api/actions")
                .json(&json!({"action":"provider_disable","params":{"id":"baidu-oneapi"}}))
                .send()
                .await
                .unwrap();
            if response.status() != 409 {
                assert_eq!(response.status(), 200);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        loop {
            let alive = tokio::process::Command::new("/bin/kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()
                .await
                .unwrap()
                .success();
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("disconnect must reap the nested login and unlock actions");
}

#[tokio::test]
async fn native_plugin_panel_routes_enforce_auth_and_trust_boundaries() {
    let root = tempfile::tempdir().unwrap();
    let panel = Panel::start(root.path()).await;

    let unauth = panel
        .client
        .get(format!("{}/api/native-plugins", panel.url))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    let authed = panel
        .client
        .get(format!("{}/api/native-plugins", panel.url))
        .bearer_auth(&panel.token)
        .send()
        .await
        .unwrap();
    assert_eq!(authed.status(), 200);
    let body: Value = authed.json().await.unwrap();
    assert!(body["plugins"].is_array());
    assert!(body["market_url"].as_str().is_some());

    // Local filesystem paths must be rejected from the web panel trust boundary.
    let bad_install = panel
        .post("/api/actions")
        .json(&json!({
            "action": "native_plugin_install",
            "params": { "source": "/tmp/local-plugin" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_install.status(), 400);

    // Invalid plugin id must be rejected.
    let bad_view = panel
        .client
        .get(format!("{}/api/native-plugins/INVALID_ID!/view", panel.url))
        .bearer_auth(&panel.token)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_view.status(), 400);
}

#[tokio::test]
async fn native_plugin_account_panel_reads_and_mutates_through_cli() {
    if codex_mixin::platform::agent_cli::find_command("node").is_none() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let base = root.path();
    let source = base.join("fixture");
    std::fs::create_dir(&source).unwrap();
    let fixture = json!({
        "schema_version":2,"id":"panel-accounts","name":"Panel accounts","version":"1.0.0",
        "description":"Local panel account fixture","kinds":["provider"],
        "runtime":{"kind":"node_stdio","entry":"main.mjs"},
        "plugin_api":{"major":1,"min_minor":1,"max_minor":1},
        "requires":["provider.http@1","auth.checkin@1","auth.refresh@1"],
        "capabilities":{"provider":{"provider_id":"panel-accounts","display_name":"Panel accounts",
            "protocol":"openai_chat","base_url":"https://fixture.invalid/v1","credential_purpose":"token"}},
        "permissions":{"upstream_origins":["https://fixture.invalid"],"secrets":"own_namespace",
            "credentials":{"auth.checkin":["token"],"auth.refresh":["token"]}},
        "settings_schema":[{"key":"token","label":"Credential","kind":"secret"}]
    });
    std::fs::write(source.join("mixin-plugin.json"), fixture.to_string()).unwrap();
    std::fs::write(source.join("main.mjs"),r#"
import readline from 'node:readline';
for await (const line of readline.createInterface({input:process.stdin})) {
  const {id,method,params:p}=JSON.parse(line);
  const result=method==='plugin.handshake'?{api:p.api,accepted:p.offered,implemented_actions:[],
    implemented_methods:['provider.prepare_request','provider.list_models','auth.checkin','auth.refresh']}
    :method==='auth.refresh'?{credential_update:{key:p.input.purpose,value:'SYNTHETIC-REFRESHED',
      expected_revision:p.input.credential_revision,expires_at_ms:Date.now()+300000}}:{models:[]};
  console.log(JSON.stringify({jsonrpc:'2.0',id,result}));
}
"#).unwrap();
    let install = common::tokio_cli(base)
        .args([
            "--no-tui",
            "plugin",
            "install",
            source.to_str().unwrap(),
            "--grant",
            "provider.http@1",
            "--grant",
            "auth.checkin@1",
            "--grant",
            "auth.refresh@1",
            "--grant-origin",
            "https://fixture.invalid",
            "--grant-credential",
            "auth.checkin:token",
            "--grant-credential",
            "auth.refresh:token",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        install.status.success(),
        "{}",
        String::from_utf8_lossy(&install.stderr)
    );
    let seed = common::tokio_cli(base)
        .args([
            "--no-tui",
            "plugin",
            "config",
            "set",
            "--id",
            "panel-accounts",
            "--secrets-json=@env:ACCOUNT_FIXTURE",
            "--json",
        ])
        .env("ACCOUNT_FIXTURE", r#"{"token":"SYNTHETIC-DEFAULT"}"#)
        .output()
        .await
        .unwrap();
    assert!(
        seed.status.success(),
        "{}",
        String::from_utf8_lossy(&seed.stderr)
    );
    let file = base.join("alternate");
    std::fs::write(&file, "SYNTHETIC-ALTERNATE").unwrap();
    let imported = common::tokio_cli(base)
        .args([
            "--no-tui",
            "plugin",
            "account",
            "import",
            "alternate",
            "--id",
            "panel-accounts",
            "--file",
            file.to_str().unwrap(),
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );

    let panel = Panel::start(base).await;
    let endpoint = format!("{}/api/native-plugins/panel-accounts/accounts", panel.url);
    assert_eq!(
        panel.client.get(&endpoint).send().await.unwrap().status(),
        401
    );
    let get_profiles = || panel.client.get(&endpoint).bearer_auth(&panel.token);
    let original = get_profiles().send().await.unwrap().text().await.unwrap();
    assert!(!original.contains("SYNTHETIC"));
    let original: Value = serde_json::from_str(&original).unwrap();
    assert!(
        original["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "default" && entry["selected"] == true)
    );
    for params in [
        json!({"id":"panel-accounts","operation":"use","name":"alternate"}),
        json!({"id":"panel-accounts","operation":"refresh"}),
        json!({"id":"panel-accounts","operation":"schedule","at":"10:12","timezone":"Asia/Shanghai"}),
        json!({"id":"panel-accounts","operation":"disable_checkin","purpose":"token"}),
    ] {
        let response = panel
            .post("/api/actions")
            .json(&json!({
                "action":"native_plugin_account","params":params
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = response.text().await.unwrap();
        assert!(!body.contains("SYNTHETIC"), "{body}");
    }
    let profiles: Value = get_profiles().send().await.unwrap().json().await.unwrap();
    assert!(
        profiles["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "alternate"
                && entry["selected"] == true
                && entry["expires_at_ms"].is_u64())
    );
    let checkins: Value = panel
        .client
        .get(format!(
            "{}/api/native-plugins/panel-accounts/checkins",
            panel.url
        ))
        .bearer_auth(&panel.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(checkins["schedule"]["time"], "10:12");
    assert_eq!(checkins["accounts"][0]["enabled"], false);
}

#[tokio::test]
async fn plugin_page_desktop_panel_launch_record_and_child_shutdown() {
    let root = tempfile::tempdir().unwrap();
    let mut command = common::tokio_cli(root.path());
    codex_mixin::platform::isolate_tokio_process_group(&mut command);
    let mut child = command
        .args(["panel", "--bind", "127.0.0.1:0", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let line = tokio::time::timeout(ACTION_TIMEOUT, stdout.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let record: Value = serde_json::from_str(&line).unwrap();
    let urls = record["urls"].as_array().unwrap();
    assert_eq!(urls.len(), 1);
    let access = urls[0].as_str().unwrap();
    let (origin, fragment) = access.split_once("/#").unwrap();
    assert!(origin.starts_with("http://127.0.0.1:"));
    let token = fragment.strip_prefix("home&token=").unwrap();
    assert_eq!(token.len(), 64);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client.get(origin).send().await.unwrap();
    assert_eq!(response.status(), 200);
    child.kill().await.unwrap();
    assert!(client.get(origin).send().await.is_err());
}

#[tokio::test]
async fn plugin_page_routes_enforce_auth_csp_and_input_boundaries() {
    let root = tempfile::tempdir().unwrap();
    let panel = Panel::start(root.path()).await;

    // Static shell: available without the bearer token (an iframe cannot send
    // one), but locked down to a content-hash-scoped CSP and frameable only by
    // self.
    let shell = panel
        .client
        .get(format!("{}/plugin-page.html", panel.url))
        .send()
        .await
        .unwrap();
    assert_eq!(shell.status(), 200);
    let shell_csp = shell
        .headers()
        .get("content-security-policy")
        .expect("shell must carry its own CSP")
        .to_str()
        .unwrap()
        .to_owned();
    for directive in [
        "default-src 'none'",
        "script-src 'sha256-",
        "style-src 'sha256-",
        "blob:",
        "connect-src 'none'",
        "frame-src 'none'",
        "worker-src 'none'",
        "frame-ancestors 'self'",
    ] {
        assert!(
            shell_csp.contains(directive),
            "missing {directive} in {shell_csp}"
        );
    }
    assert!(
        !shell_csp.contains("'nonce-"),
        "shell CSP must not use nonces: {shell_csp}"
    );
    assert!(
        !shell_csp.contains("'unsafe-inline'"),
        "shell CSP must be hash-based: {shell_csp}"
    );
    assert!(!shell_csp.contains("allow-same-origin"));
    assert_eq!(
        shell
            .headers()
            .get("x-frame-options")
            .and_then(|value| value.to_str().ok()),
        Some("SAMEORIGIN")
    );
    let shell_body = shell.text().await.unwrap();
    assert!(!shell_body.contains("__PLUGIN_PAGE"));
    assert!(!shell_body.contains("nonce="));
    assert!(shell_body.contains("<style>"));
    assert!(shell_body.contains("<script>"));
    assert!(!shell_body.contains("src=\"/plugin-page-sdk.js\""));

    // The SDK asset is same-origin first-party JS, not frameable.
    let sdk = panel
        .client
        .get(format!("{}/plugin-page-sdk.js", panel.url))
        .send()
        .await
        .unwrap();
    assert_eq!(sdk.status(), 200);
    assert_eq!(
        sdk.headers()
            .get("x-frame-options")
            .and_then(|value| value.to_str().ok()),
        Some("DENY")
    );

    // The regular panel page keeps its stricter CSP and DENY framing.
    let index = panel
        .client
        .get(format!("{}/", panel.url))
        .send()
        .await
        .unwrap();
    assert_eq!(index.status(), 200);
    assert!(
        index
            .headers()
            .get("content-security-policy")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("default-src 'self'"))
    );
    assert_eq!(
        index
            .headers()
            .get("x-frame-options")
            .and_then(|value| value.to_str().ok()),
        Some("DENY")
    );

    // Token-bearing page routes always require the bearer token, including on
    // malformed input: auth is checked before validation.
    let page_url = format!("{}/api/native-plugins/usage-glance/page", panel.url);
    let read_url = format!(
        "{}/api/native-plugins/usage-glance/page-read?name=usage:summary&period=today&revision=abc",
        panel.url
    );
    let options_url = format!("{}/api/native-plugins/usage-glance/page/options", panel.url);
    let asset_url = format!(
        "{}/api/native-plugins/usage-glance/page/asset?revision=abc&path=page%2Fextra.json",
        panel.url
    );
    let panels_url = format!("{}/api/plugin-pages", panel.url);
    let embedded_url = format!(
        "{}/api/native-plugins/usage-glance/page/panel?panel=summary",
        panel.url
    );
    assert_eq!(
        panel.client.get(&panels_url).send().await.unwrap().status(),
        401
    );
    assert_eq!(
        panel
            .client
            .get(&embedded_url)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        panel
            .client
            .post(format!(
                "{}/api/native-plugins/usage-glance/page/service",
                panel.url
            ))
            .json(&json!({"revision":"abc","method":"echo","params":{}}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let listed = panel
        .client
        .get(&panels_url)
        .bearer_auth(&panel.token)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    assert_eq!(
        listed.json::<Value>().await.unwrap(),
        json!({"pages":[],"panels":[]})
    );
    assert_eq!(
        panel.client.get(&page_url).send().await.unwrap().status(),
        401
    );
    assert_eq!(
        panel.client.get(&read_url).send().await.unwrap().status(),
        401
    );
    assert_eq!(
        panel.client.get(&asset_url).send().await.unwrap().status(),
        401
    );
    assert_eq!(
        panel
            .client
            .get(format!("{options_url}?revision=abc"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        panel
            .client
            .post(&options_url)
            .json(&json!({"revision": "abc", "values": {"period": "7d"}}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    // Input validation stays inside the panel trust boundary.
    assert_eq!(
        panel
            .client
            .get(format!("{}/api/native-plugins/BAD!/page", panel.url))
            .bearer_auth(&panel.token)
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    for query in [
        "name=other&period=today&revision=abc",
        "name=usage:summary&period=1y&revision=abc",
        "name=usage:summary&period=today&revision=",
        "name=usage:summary&period=today&revision=bad%20rev",
        "name=usage:day&tz=UTC&revision=bad%20rev",
        "name=providers:list&revision=",
    ] {
        let response = panel
            .client
            .get(format!(
                "{}/api/native-plugins/usage-glance/page-read?{query}",
                panel.url
            ))
            .bearer_auth(&panel.token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "query {query} must be rejected");
    }
    for body in [
        json!({"revision": "abc", "values": ["today"]}),
        json!({"revision": "abc", "values": "today"}),
        json!({"revision": "bad rev", "values": {"period": "today"}}),
        json!({"values": {"period": "today"}}),
    ] {
        let response = panel
            .post("/api/native-plugins/usage-glance/page/options")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "body {body} must be rejected");
    }

    // Well-formed requests for an unknown plugin reach the CLI and fail there
    // (never surface a fake 2xx from the panel).
    let missing = panel
        .client
        .get(format!(
            "{}/api/native-plugins/no-such-plugin/page",
            panel.url
        ))
        .bearer_auth(&panel.token)
        .send()
        .await
        .unwrap();
    assert!(missing.status().is_client_error() || missing.status().is_server_error());
    let missing_read = panel
        .client
        .get(format!(
            "{}/api/native-plugins/no-such-plugin/page-read?name=usage:summary&period=today&revision=abc",
            panel.url
        ))
        .bearer_auth(&panel.token)
        .send()
        .await
        .unwrap();
    assert!(missing_read.status().is_client_error() || missing_read.status().is_server_error());
    let missing_options = panel
        .post("/api/native-plugins/no-such-plugin/page/options")
        .json(&json!({"revision": "abc", "values": {"period": "today"}}))
        .send()
        .await
        .unwrap();
    assert!(
        missing_options.status().is_client_error() || missing_options.status().is_server_error()
    );
}
