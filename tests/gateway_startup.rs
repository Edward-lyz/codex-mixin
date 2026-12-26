use std::fs;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use chrono::{Local, Timelike};
use codex_mixin::config::{
    GatewayConfig, StoredGatewayConfig, ThinkingMode, load_stored_config_from_path,
    save_stored_config_to_path,
};
use codex_mixin::provider::{
    CONFIG_VERSION, ModelSelectionMode, OAuthCredentialSource, ProviderDefinition, ProviderModel,
    ProviderModelSource, ProviderOAuthBinding, ProviderPreset, QuotaWarmupPolicy,
};
use codex_mixin::server::{ServeExit, serve_on_listener};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;
use wait_timeout::ChildExt;

mod common;

// Windows startup also runs ACL subprocesses; network independence is checked
// by keeping the catalog connection open until the gateway serves healthz.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const DAEMON_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

struct DaemonGuard<'a>(&'a std::path::Path);

impl Drop for DaemonGuard<'_> {
    fn drop(&mut self) {
        let stopped = common::cli(self.0)
            .args(["stop", "--allow-codex-disconnect"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .and_then(
                |mut child| match child.wait_timeout(Duration::from_secs(15))? {
                    Some(status) => Ok(status),
                    None => {
                        child.kill()?;
                        child.wait()?;
                        Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "test daemon cleanup timed out",
                        ))
                    }
                },
            );
        if !stopped
            .as_ref()
            .is_ok_and(std::process::ExitStatus::success)
        {
            eprintln!(
                "failed to stop test daemon in {}: {stopped:?}",
                self.0.display()
            );
            assert!(std::thread::panicking(), "test daemon cleanup failed");
        }
    }
}

#[derive(Deserialize)]
struct RuntimeMetadata {
    bind: String,
}

async fn daemon_control(root: &std::path::Path, arguments: &[&str]) -> std::process::Output {
    let stdout = root.join("daemon-control.stdout");
    let stderr = root.join("daemon-control.stderr");
    // A detached Windows child can retain inherited pipe handles. Wait for
    // the control process itself, with logs in files instead of waiting for EOF.
    let mut child = common::tokio_cli(root)
        .args(arguments)
        .stdout(fs::File::create(&stdout).unwrap())
        .stderr(fs::File::create(&stderr).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = tokio::time::timeout(DAEMON_COMMAND_TIMEOUT, child.wait())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "daemon control timed out: {arguments:?}; {}",
                fs::read_to_string(&stderr).unwrap()
            )
        })
        .unwrap();
    std::process::Output {
        status,
        stdout: fs::read(stdout).unwrap(),
        stderr: fs::read(stderr).unwrap(),
    }
}

async fn wait_for_runtime(
    path: &std::path::Path,
    child: &mut tokio::process::Child,
) -> RuntimeMetadata {
    let runtime = tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            if let Ok(raw) = fs::read(path)
                && let Ok(runtime) = serde_json::from_slice::<RuntimeMetadata>(&raw)
            {
                break runtime;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    match runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            let status = child.try_wait().expect("inspect gateway process status");
            panic!("gateway did not publish runtime metadata: {error}; child status: {status:?}")
        }
    }
}

/// The foreground service runs the periodic discovery routine on its first tick.
/// A changed upstream catalog must become visible after a real gateway reload
/// on the same listener before an existing Messages stream is allowed to end.
#[tokio::test]
async fn discovery_reloads_enabled_anthropic_provider_without_inference() {
    use codex_mixin::provider::ProviderProtocol;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
    let starts = Arc::new(Notify::new());
    let gets = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let completions = Arc::new(AtomicUsize::new(0));
    let finish_message = Arc::new(Notify::new());
    let app = Router::new()
        .route("/v1/models", axum::routing::get({
            let starts = starts.clone();
            let gets = gets.clone();
            let release = release.clone();
            move || {
                gets.fetch_add(1, Ordering::SeqCst);
                let (starts, release) = (starts.clone(), release.clone());
                async move {
                    starts.notify_one();
                    release.notified().await;
                    axum::Json(json!({"data": [
                        {"id":"old-model","supports_tool_search":true},
                        {"id":"declared","supports_web_search":true,"supports_tool_search":false}
                    ]}))
                }
            }
        }))
        .fallback(post({
            let completions = completions.clone();
            let finish_message = finish_message.clone();
            move |axum::Json(body): axum::Json<Value>| {
                completions.fetch_add(1, Ordering::SeqCst);
                let finish = finish_message.clone();
                async move {
                    let body = if body["messages"].to_string().contains("hold this stream") {
                        axum::body::Body::from_stream(async_stream::stream! {
                            yield Ok::<_, std::convert::Infallible>(
                                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_test\",\"role\":\"assistant\",\"model\":\"old-model\",\"content\":[],\"usage\":{\"input_tokens\":1}}}\n\n"
                            );
                            finish.notified().await;
                            yield Ok(concat!(
                                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"still here\"}}\n\n",
                                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                            ));
                        })
                    } else {
                        common::web_search_sse().into()
                    };
                    ([(header::CONTENT_TYPE,"text/event-stream")], body)
                }
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut provider = ProviderPreset::Custom.create("custom", "fixture-key");
    provider.protocol = ProviderProtocol::AnthropicMessages;
    provider.api_path = "/v1/messages".to_owned();
    provider.base_url = upstream.clone();
    provider.quota_url = Some(format!("{upstream}/quota"));
    provider.models_refreshed_at_ms = Some(1);
    provider.selected_models = vec!["old-model".into()];
    provider.cached_models = vec![ProviderModel {
        id: "old-model".into(),
        ..Default::default()
    }];
    let directory = tempfile::tempdir().unwrap();
    save_stored_config_to_path(
        &directory.path().join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            gateway_api_key: Some("fixture-gateway-key".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut gateway = common::Gateway(
        common::tokio_cli(directory.path())
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let runtime = wait_for_runtime(&directory.path().join("runtime.json"), &mut gateway.0).await;
    tokio::time::timeout(STARTUP_TIMEOUT, starts.notified())
        .await
        .expect("no scheduled metadata GET");
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let list = || {
        client
            .get(format!("http://{}/v1/models", runtime.bind))
            .bearer_auth("fixture-gateway-key")
            .send()
    };
    let initial: Value = list()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(initial["data"][0]["id"], "old-model-custom");
    assert!(initial["data"][0].get("supports_web_search").is_none());
    assert_eq!(completions.load(Ordering::SeqCst), 0);
    let mut stream = client
        .post(format!("http://{}/v1/messages", runtime.bind))
        .bearer_auth("fixture-gateway-key")
        .json(
            &json!({"model":"old-model-custom","max_tokens":32,"stream":true,
            "messages":[{"role":"user","content":"hold this stream"}]}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let first = tokio::time::timeout(STARTUP_TIMEOUT, stream.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        std::str::from_utf8(&first)
            .unwrap()
            .contains("message_start")
    );
    let mut handshake = format!("ws://{}/v1/responses", runtime.bind)
        .into_client_request()
        .unwrap();
    handshake.headers_mut().insert(
        header::AUTHORIZATION,
        "Bearer fixture-gateway-key".parse().unwrap(),
    );
    let (mut session, _) = tokio_tungstenite::connect_async(handshake).await.unwrap();
    release.notify_one();
    let models = tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            let response = list()
                .await
                .expect("catalog reload interrupted the listener during a live Messages stream");
            if let Ok(catalog) = response.json::<Value>().await
                && let Some(models) = catalog["data"].as_array()
                && models.iter().any(|m| m["id"] == "declared-custom")
            {
                break models.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("gateway did not reload the refreshed catalog");
    let old = models
        .iter()
        .find(|m| m["id"] == "old-model-custom")
        .unwrap();
    assert_eq!(old["supports_tool_search"], true);
    assert!(old.get("supports_web_search").is_none());
    let declared = models
        .iter()
        .find(|m| m["id"] == "declared-custom")
        .unwrap();
    assert_eq!(declared["supports_web_search"], true);
    assert_eq!(declared["supports_tool_search"], false);
    for _ in 0..3 {
        let catalog: Value = list()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            catalog["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|model| model["id"] == "declared-custom")
        );
    }
    // A fresh request must actually route, not just see the catalog entry.
    let new_turn = client
        .post(format!("http://{}/v1/messages", runtime.bind))
        .bearer_auth("fixture-gateway-key")
        .json(
            &json!({"model":"declared-custom","max_tokens":32,"stream":true,
            "messages":[{"role":"user","content":"new route"}]}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(new_turn.contains("message_stop"));
    let health: Value = client
        .get(format!("http://{}/healthz", runtime.bind))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["activity"]["active_requests"], 1);
    finish_message.notify_one();
    let tail = tokio::time::timeout(STARTUP_TIMEOUT, stream.text())
        .await
        .unwrap()
        .unwrap();
    assert!(tail.contains("still here") && tail.contains("message_stop"));
    assert_eq!(completions.load(Ordering::SeqCst), 2);
    let get_count = gets.load(Ordering::SeqCst);
    let output = common::tokio_cli(directory.path())
        .args(["--no-tui", "probe-web-search", "--json"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(summary["attempted"], 1);
    assert_eq!(summary["supported"], 2);
    let evidence = directory.path().join("web-search-capabilities.json");
    let committed = fs::metadata(&evidence).unwrap().modified().unwrap();
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            let catalog: Value = list()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            if catalog["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == "old-model-custom" && m["supports_web_search"] == true)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("running gateway did not adopt the explicit positive result");
    assert_eq!(completions.load(Ordering::SeqCst), 3);
    assert_eq!(gets.load(Ordering::SeqCst), get_count);
    // A connection opened before the capability change is still usable.
    session
        .send(Message::Ping(b"same-connection".as_slice().into()))
        .await
        .unwrap();
    let pong = tokio::time::timeout(STARTUP_TIMEOUT, session.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(pong, Message::Pong(payload) if payload.as_ref() == b"same-connection"));
    assert_eq!(
        fs::metadata(evidence).unwrap().modified().unwrap(),
        committed
    );
}

#[tokio::test]
async fn cache_hit_rates_keep_unreported_prompts_out_after_restart() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|axum::Json(body): axum::Json<Value>| async move {
            let mut usage = json!({"prompt_tokens":100,"completion_tokens":2});
            if body["model"] == "miss" {
                usage["prompt_tokens_details"] = json!({"cached_tokens":0});
            } else if body["messages"].to_string().contains("measured-hit") {
                usage["prompt_tokens_details"] = json!({"cached_tokens":80});
            }
            let chunk = json!({
                "id":"sample","object":"chat.completion.chunk","model":body["model"],
                "choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}],
                "usage":usage
            });
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut provider = ProviderPreset::Custom.create("local", "fixture-key");
    provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    provider.protocol = codex_mixin::provider::ProviderProtocol::OpenAiChat;
    provider.api_path = "/v1/chat/completions".into();
    provider.model_source = ProviderModelSource::Static;
    for model in ["unknown", "miss", "mixed"] {
        provider.selected_models.push(model.into());
        provider.cached_models.push(ProviderModel {
            id: model.into(),
            ..Default::default()
        });
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            official_selected_models: Some(Vec::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut daily = Vec::new();
    for restart in [false, true] {
        let runtime = root.join(format!("runtime-{restart}.json"));
        let mut gateway = common::Gateway(
            common::tokio_cli(root)
                .env("CODEX_GATEWAY_RUNTIME_FILE", &runtime)
                .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
                .stdout(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap(),
        );
        let address = wait_for_runtime(&runtime, &mut gateway.0).await.bind;
        let usage = async |args: &[&str]| {
            let output = common::tokio_cli(root)
                .env("CODEX_GATEWAY_RUNTIME_FILE", &runtime)
                .args(["--no-tui", "usage", "--json"])
                .args(args)
                .output()
                .await
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            serde_json::from_slice::<Vec<Value>>(&output.stdout).unwrap()
        };
        if !restart {
            for (model, prompt) in [
                ("unknown", "plain"),
                ("miss", "plain"),
                ("mixed", "plain"),
                ("mixed", "measured-hit"),
            ] {
                client
                    .post(format!("http://{address}/v1/chat/completions"))
                    .json(&json!({"model":format!("{model}-local"),"stream":true,
                        "messages":[{"role":"user","content":prompt}]}))
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap();
            }
            // Reading turns flushes pending SQLite writes before the process stops.
            assert_eq!(usage(&["--turns"]).await.len(), 4);
        }
        let totals = usage(&[]).await;
        let row = |model: &str| totals.iter().find(|row| row["model_id"] == model).unwrap();
        assert_eq!(row("unknown")["cache_hit_percent"], Value::Null);
        assert_eq!(row("miss")["cache_hit_percent"], 0.0);
        assert_eq!(row("mixed")["cache_hit_percent"], 80.0);
        assert_eq!(row("mixed")["input_tokens"], 120);
        assert_eq!(row("mixed")["cache_read_tokens"], 80);
        // Allow the requests to straddle a UTC midnight.
        let days = usage(&["--daily", "--days", "2"]).await;
        assert!(days.len() >= 3);
        daily.push(
            days.iter()
                .map(|row| json!([row["day"], row["model_id"], row["cache_hit_percent"]]))
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(daily[0], daily[1]);
}

#[tokio::test]
async fn daemon_upgrade_keeps_bind_mode() {
    enum Replacement {
        Outdated,
        ConfigChanged,
        MissingRuntime,
        ForegroundChanged,
    }
    for (reason, explicit) in [
        (Replacement::Outdated, false),
        (Replacement::Outdated, true),
        (Replacement::ConfigChanged, false),
        (Replacement::MissingRuntime, false),
        (Replacement::ForegroundChanged, false),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let config_path = root.join("config.json");
        let runtime_path = root.join("runtime.json");
        let codex_home = root.join("codex");
        fs::create_dir_all(&codex_home).unwrap();
        let mut provider = ProviderPreset::Custom.create("static", "upstream-key");
        provider.base_url = "http://127.0.0.1:9".to_owned();
        provider.model_source = ProviderModelSource::Static;
        provider.selected_models = vec!["test-model".to_owned()];
        provider.cached_models = vec![ProviderModel {
            id: "test-model".to_owned(),
            ..Default::default()
        }];
        save_stored_config_to_path(
            &config_path,
            &StoredGatewayConfig {
                providers: vec![provider],
                official_selected_models: Some(Vec::new()),
                ..Default::default()
            },
        )
        .unwrap();
        let _cleanup = DaemonGuard(root);
        let started = daemon_control(root, &["start", "--daemon", "--bind", "127.0.0.1:0"]).await;
        assert!(
            started.status.success(),
            "{}",
            String::from_utf8_lossy(&started.stderr)
        );
        let mut runtime: serde_json::Value =
            serde_json::from_slice(&fs::read(&runtime_path).unwrap()).unwrap();
        let old_bind = runtime["bind"].as_str().unwrap().to_owned();
        let old_address: std::net::SocketAddr = old_bind.parse().unwrap();
        assert!(!(8000..=9000).contains(&old_address.port()));
        let mut stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
        stored.gateway_bind = Some(old_bind.clone());
        save_stored_config_to_path(&config_path, &stored).unwrap();
        // An unspecified bind does not itself replace a healthy explicitly
        // chosen out-of-range port (including a pending same-bind file write).
        let kept = daemon_control(root, &["start", "--daemon"]).await;
        assert!(
            kept.status.success(),
            "{}",
            String::from_utf8_lossy(&kept.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&runtime_path).unwrap()).unwrap()["pid"],
            runtime["pid"]
        );
        match reason {
            Replacement::Outdated => {
                runtime["version"] = serde_json::json!("0.0.0");
                fs::write(&runtime_path, serde_json::to_vec(&runtime).unwrap()).unwrap();
            }
            Replacement::ConfigChanged | Replacement::ForegroundChanged => {
                // A real endpoint change still requires listener replacement.
                // An automatic start must allocate, not pin this sentinel.
                stored.gateway_bind = Some("127.0.0.1:0".into());
                save_stored_config_to_path(&config_path, &stored).unwrap();
                if matches!(reason, Replacement::ForegroundChanged) {
                    fs::remove_file(root.join("daemon.json")).unwrap();
                }
            }
            Replacement::MissingRuntime => fs::remove_file(&runtime_path).unwrap(),
        }
        let codex_config = codex_home.join("config.toml");
        fs::write(&codex_config, format!(
            "# codex-mixin managed config\nmodel_provider = 'codex-mixin-custom'\n[model_providers.codex-mixin-custom]\nbase_url = 'http://{old_bind}/v1'\nwire_api = 'responses'\n"
        )).unwrap();
        let mut arguments = vec!["start", "--daemon"];
        if explicit {
            arguments.extend(["--bind", &old_bind]);
        }
        let replaced = daemon_control(root, &arguments).await;
        assert!(
            replaced.status.success(),
            "{}",
            String::from_utf8_lossy(&replaced.stderr)
        );
        let new_runtime: serde_json::Value =
            serde_json::from_slice(&fs::read(&runtime_path).unwrap()).unwrap();
        assert_ne!(new_runtime["pid"], runtime["pid"]);
        let new_bind = new_runtime["bind"].as_str().unwrap();
        let new_address: std::net::SocketAddr = new_bind.parse().unwrap();
        if explicit {
            assert_eq!(new_bind, old_bind);
        } else {
            assert!((8000..=9000).contains(&new_address.port()), "{new_address}");
        }
        let stored = load_stored_config_from_path(&config_path).unwrap().unwrap();
        assert_eq!(stored.gateway_bind.as_deref(), Some(new_bind));
        let client_config = fs::read_to_string(&codex_config).unwrap();
        assert!(
            client_config.contains(&format!("http://{new_bind}/v1")),
            "{client_config}"
        );
    }
}

#[tokio::test]
async fn usage_provider_filters_totals_and_daily_rows_for_shared_models() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let providers = ["relay", "relay-alt"].map(|id| {
        let mut provider = ProviderPreset::Custom.create(id, "fixture-key");
        provider.base_url = "http://127.0.0.1:9".into();
        provider.model_source = ProviderModelSource::Static;
        provider.selected_models = vec!["shared".into()];
        provider.cached_models = vec![ProviderModel {
            id: "shared".into(),
            ..Default::default()
        }];
        provider
    });
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: providers.into(),
            official_selected_models: Some(Vec::new()),
            ..Default::default()
        },
    )
    .unwrap();
    // A stopped gateway's ledger, with different prices for the same model.
    rusqlite::Connection::open(root.join("usage.sqlite3"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE token_usage AS
             SELECT 'relay' AS provider_id, 'shared' AS model_id, 1 AS request_count,
                    40 AS input_tokens, 60 AS cache_read_tokens, 0 AS cache_creation_tokens,
                    3 AS output_tokens, 60 AS observed_cache_read_tokens,
                    40 AS observed_uncached_input_tokens, 0.25 AS estimated_cost_usd
             UNION ALL SELECT 'relay-alt', 'shared', 7, 140, 0, 0, 30, 0, 140, 5.0;
             CREATE TABLE token_usage_daily AS
             SELECT unixepoch() / 86400 AS day, * FROM token_usage;",
        )
        .unwrap();
    let mut gateway = common::Gateway(
        common::tokio_cli(root)
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    wait_for_runtime(&root.join("runtime.json"), &mut gateway.0).await;
    let read = async |args: &[&str]| {
        let output = common::tokio_cli(root)
            .args(["--no-tui", "usage"])
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    for view in [&[][..], &["--days", "2"], &["--daily", "--days", "2"]] {
        let mut args = view.to_vec();
        args.extend(["--provider", "relay"]);
        let text = read(&args).await;
        assert!(text.contains("relay/shared"), "{text}");
        assert!(!text.contains("relay-alt"), "{text}");
        args.push("--json");
        let rows: Vec<Value> = serde_json::from_str(&read(&args).await).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["provider_id"], "relay");
        assert_eq!(rows[0]["estimated_cost_usd"], 0.25);
        assert_eq!(rows[0]["cache_hit_percent"], 60.0);
    }
    let missing = read(&["--daily", "--provider", "absent", "--json"]).await;
    assert_eq!(serde_json::from_str::<Value>(&missing).unwrap(), json!([]));
    let all = read(&["--json"]).await;
    assert_eq!(serde_json::from_str::<Vec<Value>>(&all).unwrap().len(), 2);
}

#[tokio::test]
async fn context_save_restarts_once_and_unchanged_save_keeps_the_gateway() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let mut provider = ProviderPreset::Custom.create("local", "fixture-key");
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
            providers: vec![provider],
            official_selected_models: Some(Vec::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let _cleanup = DaemonGuard(root);
    let started = daemon_control(root, &["start", "--daemon", "--bind", "127.0.0.1:0"]).await;
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let runtime_path = root.join("runtime.json");
    let before: serde_json::Value =
        serde_json::from_slice(&fs::read(&runtime_path).unwrap()).unwrap();
    let starts = || {
        fs::read_to_string(root.join("gateway.log"))
            .unwrap()
            .matches("gateway process starting")
            .count()
    };
    let initial_starts = starts();
    let arguments = &[
        "--no-tui",
        "--json-errors",
        "context",
        "config",
        "set",
        "--enabled",
        "true",
        "--json",
    ];
    let saved = daemon_control(root, arguments).await;
    assert!(
        saved.status.success(),
        "{}",
        String::from_utf8_lossy(&saved.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&saved.stdout).unwrap();
    assert_eq!(payload["context"]["enabled"], true);
    let after: serde_json::Value =
        serde_json::from_slice(&fs::read(&runtime_path).unwrap()).unwrap();
    assert_ne!(before["pid"], after["pid"]);
    assert_eq!(
        starts(),
        initial_starts + 1,
        "one save must start exactly one replacement"
    );
    let unchanged = daemon_control(root, arguments).await;
    assert!(
        unchanged.status.success(),
        "{}",
        String::from_utf8_lossy(&unchanged.stderr)
    );
    let same: serde_json::Value =
        serde_json::from_slice(&fs::read(&runtime_path).unwrap()).unwrap();
    assert_eq!(after["pid"], same["pid"]);
    assert_eq!(starts(), initial_starts + 1);
    let stopped = daemon_control(root, &["stop", "--allow-codex-disconnect"]).await;
    assert!(stopped.status.success());
    let offline = daemon_control(
        root,
        &[
            "--no-tui",
            "--json-errors",
            "context",
            "config",
            "set",
            "--enabled",
            "false",
            "--json",
        ],
    )
    .await;
    assert!(
        offline.status.success(),
        "{}",
        String::from_utf8_lossy(&offline.stderr)
    );
    assert!(
        !runtime_path.exists(),
        "saving a stopped gateway must keep it stopped"
    );
    assert_eq!(starts(), initial_starts + 1);
}

async fn static_route_provider(
    models: &[(&str, Option<bool>)],
) -> (ProviderDefinition, Arc<AtomicUsize>) {
    use codex_mixin::provider::ProviderProtocol;

    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let upstream = Router::new().fallback(move || {
        count.fetch_add(1, Ordering::SeqCst);
        async { StatusCode::NOT_FOUND }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut provider = ProviderPreset::Custom.create("static", "fixture-key");
    provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    provider.protocol = ProviderProtocol::OpenAiResponses;
    provider.api_path = "/v1/responses".into();
    provider.model_source = ProviderModelSource::Static;
    for &(name, native) in models {
        provider.selected_models.push(name.into());
        provider.cached_models.push(ProviderModel {
            id: name.into(),
            supports_function_tools: Some(true),
            supports_tool_search: native,
            ..Default::default()
        });
    }
    (provider, requests)
}

fn legacy_route_row(slug: &str, flag: bool) -> Value {
    json!({
        "slug":slug, "codex_mixin_managed":true, "codex_mixin_upstream_model":slug,
        "supports_search_tool":flag
    })
}

fn catalog_row<'a>(catalog: &'a Value, slug: &str) -> &'a Value {
    catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == slug)
        .unwrap_or_else(|| panic!("missing model {slug}"))
}

#[tokio::test]
async fn startup_corrects_legacy_route_discovery_without_a_provider_refresh() {
    use codex_mixin::config::FailoverRoute;

    let (provider, requests) = static_route_provider(&[
        ("primary", Some(false)),
        ("backup", Some(true)),
        ("unknown", None),
    ])
    .await;
    let route = |id: &str, fallback: &str| FailoverRoute {
        id: Some(id.into()),
        source: "primary-static".into(),
        fallbacks: vec![fallback.into()],
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            gateway_api_key: Some("fixture-gateway-key".into()),
            failover_routes: vec![
                route("books", "backup-static"),
                route("gemini-backup", "unknown-static"),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    let home = root.join("codex");
    fs::create_dir_all(&home).unwrap();
    let config = home.join("config.toml");
    fs::write(
        &config,
        concat!(
            "model_provider = 'codex-mixin-custom'\nmodel_catalog_json = 'catalog.json'\n",
            "model = 'auto/books'\napproval_policy = 'on-request'\n",
            "[model_providers.codex-mixin-custom]\n",
            "base_url = 'http://127.0.0.1:8317/v1'\nwire_api = 'responses'\n",
            "[model_providers.personal]\nname = 'Personal'\nbase_url = 'https://user.example/v1'\n",
        ),
    )
    .unwrap();
    let catalog = home.join("catalog.json");
    let personal = json!({"slug":"auto/personal","supports_search_tool":true,"notes":"keep"});
    fs::write(
        &catalog,
        serde_json::to_vec(&json!({"models":[
            legacy_route_row("auto/gemini-backup", true), legacy_route_row("auto/books", false), personal
        ]}))
        .unwrap(),
    )
    .unwrap();

    let mut first = None;
    for pass in 0..2 {
        let live = start_and_read_route_catalog(root, pass).await;
        let bytes = fs::read(&catalog).unwrap();
        let saved: Value = serde_json::from_slice(&bytes).unwrap();
        for (slug, expected) in [("auto/gemini-backup", false), ("auto/books", true)] {
            for doc in [&live, &saved] {
                assert_eq!(
                    catalog_row(doc, slug)["supports_search_tool"],
                    expected,
                    "{slug} on pass {pass}"
                );
            }
        }
        assert_eq!(saved["models"][2], personal);
        let user = fs::read_to_string(&config)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert_eq!(user["approval_policy"].as_str(), Some("on-request"));
        assert_eq!(user["model"].as_str(), Some("auto/books"));
        assert_eq!(
            user["model_providers"]["personal"]["base_url"].as_str(),
            Some("https://user.example/v1")
        );
        if let Some(previous) = &first {
            assert_eq!(previous, &bytes, "repeated refresh changed the catalog");
        }
        first = Some(bytes);
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn named_primary_route_discovery_survives_startup_and_oauth_template_refresh() {
    use codex_mixin::clients::codex;
    use codex_mixin::config::FailoverRoute;
    use codex_mixin::provider::DefaultOpenAiAccount;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let home = root.join("codex");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(root.join("oauth/accounts")).unwrap();
    let login = serde_json::to_vec(&json!({"tokens":{
        "access_token":"fixture-token","account_id":"fixture-account"
    }}))
    .unwrap();
    fs::write(home.join("auth.json"), &login).unwrap();
    fs::write(root.join("oauth/accounts/work.json"), &login).unwrap();

    let (backup, requests) = static_route_provider(&[("backup", Some(false))]).await;
    let mut work = ProviderPreset::OpenAi.create("work", "");
    work.base_url.clone_from(&backup.base_url);
    work.oauth = Some(ProviderOAuthBinding::new(
        OAuthCredentialSource::Account,
        Some("fixture-account".into()),
    ));
    work.model_source = ProviderModelSource::Static;
    work.model_selection = ModelSelectionMode::Selected;
    work.selected_models = vec!["gpt-x".into(), "gpt-cached".into()];
    // The provider cache is missing one selected model and explicitly
    // disagrees with the account directory for the other.
    work.cached_models = vec![ProviderModel {
        id: "gpt-cached".into(),
        supports_tool_search: Some(false),
        supports_function_tools: Some(true),
        ..Default::default()
    }];
    let route = |id: &str, model: &str| FailoverRoute {
        id: Some(id.into()),
        source: format!("official:{model}"),
        fallbacks: vec!["backup-static".into()],
    };
    let stored = StoredGatewayConfig {
        providers: vec![work, backup],
        default_openai_account: Some(DefaultOpenAiAccount::new("work")),
        gateway_api_key: Some("fixture-gateway-key".into()),
        failover_routes: vec![route("books", "gpt-x"), route("cached", "gpt-cached")],
        ..Default::default()
    };
    fs::write(
        root.join("config.json"),
        serde_json::to_vec(&stored).unwrap(),
    )
    .unwrap();
    let account = json!({
        "codex_mixin_source":"https://chatgpt.com/backend-api/codex/models",
        "codex_mixin_account_id":"fixture-account",
        "models":[
            {"slug":"gpt-x","visibility":"list","supports_search_tool":true},
            {"slug":"gpt-cached","visibility":"list","supports_search_tool":true}
        ]
    });
    fs::write(
        root.join("official-models.json"),
        serde_json::to_vec(&account).unwrap(),
    )
    .unwrap();
    let catalog = home.join("catalog.json");
    let mut doc = toml_edit::DocumentMut::new();
    codex::upsert(
        &mut doc,
        Some("auto/books"),
        &catalog,
        "http://127.0.0.1:9/v1",
        "text",
        Some("fixture-client-key"),
        true,
    )
    .unwrap();
    fs::write(home.join("config.toml"), codex::serialize(&doc)).unwrap();
    fs::write(
        &catalog,
        serde_json::to_vec(&json!({"models":[
            legacy_route_row("auto/books", false), legacy_route_row("auto/cached", true)
        ]}))
        .unwrap(),
    )
    .unwrap();
    let assert_discovery = |catalog: &Value| {
        for (slug, expected) in [("auto/books", true), ("auto/cached", false)] {
            assert_eq!(
                catalog_row(catalog, slug)["supports_search_tool"],
                expected,
                "{slug}"
            );
        }
    };
    let mut first = None;
    for pass in 0..2 {
        let live = start_and_read_route_catalog(root, pass).await;
        assert_discovery(&live);
        assert_eq!(
            catalog_row(&live, "gpt-x-work")["supports_search_tool"],
            true
        );
        assert_eq!(
            catalog_row(&live, "gpt-cached-work")["supports_search_tool"],
            false
        );
        let bytes = fs::read(&catalog).unwrap();
        let saved = serde_json::from_slice(&bytes).unwrap();
        assert_discovery(&saved);
        if let Some(previous) = &first {
            assert_eq!(previous, &bytes, "second startup rewrote the catalog");
        }
        first = Some(bytes);
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    // Reuse the migrated rows in the incremental OAuth refresh, then
    // regenerate the entire managed catalog from an offline template.
    let saved = serde_json::from_slice(&fs::read(&catalog).unwrap()).unwrap();
    let refreshed = codex_mixin::catalog::refresh_managed_oauth_catalog(&account, &saved).unwrap();
    assert_discovery(&refreshed);
    fs::write(
        root.join("official-template.json"),
        r#"{"models":[{"slug":"gpt-5.4-mini"}]}"#,
    )
    .unwrap();
    let metadata = root.join("metadata.json");
    fs::write(
        &metadata,
        r#"{"fixture":{"models":{"gpt-x":{"limit":{"context":128000}}}}}"#,
    )
    .unwrap();
    let result = common::tokio_cli(root)
        .args(["--no-tui", "refresh-codex-catalog"])
        .env("CODEX_GATEWAY_MODEL_METADATA", metadata)
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let rebuilt = serde_json::from_slice(&fs::read(&catalog).unwrap()).unwrap();
    assert_discovery(&rebuilt);
    assert_eq!(catalog_row(&rebuilt, "gpt-x")["supports_search_tool"], true);
    assert_eq!(requests.load(Ordering::SeqCst), 0);
}

async fn start_and_read_route_catalog(root: &std::path::Path, pass: u8) -> Value {
    let log = root.join(format!("catalog-{pass}.log"));
    let runtime = root.join(format!("runtime-{pass}.json"));
    let mut child = common::Gateway(
        common::tokio_cli(root)
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0", "--log-file"])
            .arg(&log)
            .env("CODEX_GATEWAY_RUNTIME_FILE", &runtime)
            .env("RUST_LOG", "info")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let bind = wait_for_runtime(&runtime, &mut child.0).await.bind;
    // The managed refresh runs after readiness. Wait for this pass even when
    // the first migration already left exactly the expected bytes on disk.
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            if fs::read_to_string(&log).is_ok_and(|text| {
                text.lines().any(|line| {
                    line.contains("capability_cache")
                        && line.contains("Codex model catalog refresh completed")
                })
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("managed startup refresh did not finish");
    let live = reqwest::Client::new()
        .get(format!("http://{bind}/v1/codex-model-catalog"))
        .bearer_auth("fixture-gateway-key")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    child.0.kill().await.unwrap();
    live
}

#[tokio::test]
async fn startup_does_not_wait_for_official_catalog_network() {
    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_address = proxy_listener.local_addr().unwrap();
    let (proxy_connected, proxy_connection) = tokio::sync::oneshot::channel();
    let (proxy_closed, mut proxy_close) = tokio::sync::oneshot::channel();
    let proxy_task = tokio::spawn(async move {
        let (mut connection, _) = proxy_listener.accept().await.unwrap();
        let _ = proxy_connected.send(());
        let closed = tokio::io::copy(&mut connection, &mut tokio::io::sink()).await;
        let _ = proxy_closed.send(closed);
    });

    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let gateway_config_path = directory.path().join("gateway.json");
    let runtime_path = directory.path().join("runtime.json");
    let codex_home = directory.path().join("codex");
    let catalog_path = codex_home.join("model-catalogs").join("mixin-models.json");
    fs::create_dir_all(catalog_path.parent().unwrap()).unwrap();
    let mut provider = ProviderPreset::Custom.create("static", "upstream-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["test-model".to_owned()];
    provider.cached_models = vec![ProviderModel {
        id: "test-model".to_owned(),
        ..Default::default()
    }];
    save_stored_config_to_path(
        &gateway_config_path,
        &StoredGatewayConfig {
            context: Default::default(),
            config_version: CONFIG_VERSION,
            gateway_bind: None,
            gateway_api_key: Some("gateway-key".to_owned()),
            gateway_api_keys: Vec::new(),
            cors_allowed_origins: StoredGatewayConfig::default().cors_allowed_origins,
            gateway_client_keys: codex_mixin::gateway_access::GatewayClientKeys::default(),
            compaction_secret: None,
            default_openai_account: None,
            official_ech_fallback_reason: None,
            official_ech_proxy: false,
            provider_ech: Default::default(),
            official_selected_models: None,
            official_model_contexts: Default::default(),
            official_model_order: Default::default(),
            fusion_profiles: Vec::new(),
            failover_routes: Vec::new(),
            disabled_routes: Vec::new(),
            route_order: Vec::new(),
            plugin_market_url: None,
            providers: vec![provider],
        },
    )
    .unwrap();
    fs::write(
        codex_home.join("config.toml"),
        format!(
            "# codex-mixin managed config. Run `codex-mixin uninstall-codex` to restore the previous config.\nmodel_catalog_json = {:?}\n\n[model_providers.codex-mixin]\nrequires_openai_auth = true\nsupports_websockets = true\n",
            catalog_path.to_string_lossy()
        ),
    )
    .unwrap();
    fs::write(&catalog_path, r#"{"models":[{"slug":"gpt-5.6-sol"}]}"#).unwrap();
    fs::write(
        codex_home.join("models_cache.json"),
        r#"{"client_version":"0.147.0","models":[{"slug":"gpt-5.6-sol"}]}"#,
    )
    .unwrap();
    fs::write(
        codex_home.join("auth.json"),
        r#"{"tokens":{"access_token":"official-token","account_id":"account-1"}}"#,
    )
    .unwrap();

    let proxy_url = format!("http://{proxy_address}");
    let mut child = common::tokio_cli(directory.path())
        .arg("start")
        .env("CODEX_GATEWAY_CONFIG", &gateway_config_path)
        .env("CODEX_GATEWAY_RUNTIME_FILE", &runtime_path)
        .env("CODEX_HOME", &codex_home)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("HTTPS_PROXY", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let runtime = wait_for_runtime(&runtime_path, &mut child).await;
    tokio::time::timeout(STARTUP_TIMEOUT, proxy_connection)
        .await
        .expect("official catalog request did not reach the hanging proxy")
        .unwrap();
    let runtime_bind: std::net::SocketAddr = runtime.bind.parse().unwrap();
    // The automatic default listens on loopback only.
    assert!(runtime_bind.ip().is_loopback());
    assert!((8000..=9000).contains(&runtime_bind.port()));
    let stored = load_stored_config_from_path(&gateway_config_path)
        .unwrap()
        .unwrap();
    assert_eq!(stored.gateway_bind.as_deref(), Some(runtime.bind.as_str()));
    let response = reqwest::Client::new()
        .get(format!(
            "http://{}/healthz",
            codex_mixin::config::client_address(runtime_bind)
        ))
        .send()
        .await
        .unwrap();

    assert!(response.status().is_success());
    let health: serde_json::Value = response.json().await.unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["provider_readiness"], "healthy");
    assert!(
        matches!(
            proxy_close.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ),
        "official catalog request finished before gateway readiness"
    );
    assert!(child.try_wait().unwrap().is_none());
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    proxy_task.abort();

    let config = fs::read_to_string(codex_home.join("config.toml")).unwrap();
    assert_eq!(config.matches("# codex-mixin managed config.").count(), 1);
}

#[tokio::test]
async fn usage_reports_additive_cache_samples_separately_from_billed_tokens() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    // The adapter suppresses cache metrics for Claude. Keep the whole
    // fixture static so that no provider or quota service is contacted.
    let mut provider = ProviderPreset::BaiduOneApi.create("fixture", "fixture-key");
    provider.base_url = "http://127.0.0.1:9".into();
    provider.model_source = ProviderModelSource::Static;
    provider.request_policy = Default::default();
    provider.quota_url = None;
    provider.quota_username = Some("fixture".into());
    for model in ["mixed", "miss", "unknown", "claude-hidden"] {
        provider.selected_models.push(model.into());
        provider.cached_models.push(ProviderModel {
            id: model.into(),
            ..Default::default()
        });
    }
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            official_selected_models: Some(Vec::new()),
            ..Default::default()
        },
    )
    .unwrap();
    // The mixed row has 100 unreported tokens and one measured prompt
    // with 80 reads, 10 ordinary inputs and 10 cache writes.
    rusqlite::Connection::open(root.join("usage.sqlite3"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE token_usage AS
             SELECT 'fixture' AS provider_id, 'mixed' AS model_id, 2 AS request_count,
                    110 AS input_tokens, 80 AS cache_read_tokens, 10 AS cache_creation_tokens,
                    4 AS output_tokens, 80 AS observed_cache_read_tokens,
                    20 AS observed_uncached_input_tokens
             UNION ALL SELECT 'fixture', 'miss', 1, 100, 0, 0, 2, 0, 100
             UNION ALL SELECT 'fixture', 'unknown', 1, 100, 0, 0, 2, 0, 0
             UNION ALL SELECT 'fixture', 'claude-hidden', 1, 20, 80, 0, 2, 80, 20;
             CREATE TABLE token_usage_daily AS
             SELECT unixepoch() / 86400 AS day, * FROM token_usage;",
        )
        .unwrap();
    let mut gateway = common::Gateway(
        common::tokio_cli(root)
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    wait_for_runtime(&root.join("runtime.json"), &mut gateway.0).await;
    for view in [&[][..], &["--days", "2"], &["--daily", "--days", "2"]] {
        let output = common::tokio_cli(root)
            .args(["--no-tui", "usage", "--json"])
            .args(view)
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let rows: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        let row = |model: &str| rows.iter().find(|row| row["model_id"] == model).unwrap();
        assert_eq!(row("mixed")["input_tokens"], 110);
        assert_eq!(row("mixed")["cache_creation_tokens"], 10);
        assert_eq!(row("mixed")["cache_hit_percent"], 80.0);
        assert_eq!(row("mixed")["observed_cache_read_tokens"], 80);
        assert_eq!(row("mixed")["observed_uncached_input_tokens"], 20);
        assert_eq!(row("miss")["cache_hit_percent"], 0.0);
        assert_eq!(row("miss")["observed_cache_read_tokens"], 0);
        assert_eq!(row("miss")["observed_uncached_input_tokens"], 100);
        assert_eq!(row("claude-hidden")["cache_read_tokens"], 80);
        for model in ["unknown", "claude-hidden"] {
            assert_eq!(row(model)["cache_hit_percent"], Value::Null);
            assert_eq!(row(model)["observed_cache_read_tokens"], 0);
            assert_eq!(row(model)["observed_uncached_input_tokens"], 0);
        }
    }
}

#[tokio::test]
async fn first_start_accepts_client_key_created_during_client_sync() {
    let directory = tempfile::tempdir().unwrap();
    let gateway_config_path = directory.path().join("gateway.json");
    let runtime_path = directory.path().join("runtime.json");
    let home = directory.path().join("home");
    let claude_settings = home.join(".claude").join("settings.json");
    fs::create_dir_all(claude_settings.parent().unwrap()).unwrap();

    let mut provider = ProviderPreset::Custom.create("static", "upstream-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["test-model".to_owned()];
    provider.cached_models = vec![ProviderModel {
        id: "test-model".to_owned(),
        ..ProviderModel::default()
    }];
    save_stored_config_to_path(
        &gateway_config_path,
        &StoredGatewayConfig {
            context: Default::default(),
            config_version: CONFIG_VERSION,
            gateway_bind: None,
            gateway_api_key: Some("gateway-key".to_owned()),
            gateway_api_keys: Vec::new(),
            cors_allowed_origins: StoredGatewayConfig::default().cors_allowed_origins,
            gateway_client_keys: codex_mixin::gateway_access::GatewayClientKeys::default(),
            compaction_secret: None,
            default_openai_account: None,
            official_ech_fallback_reason: None,
            official_ech_proxy: false,
            provider_ech: Default::default(),
            official_selected_models: Some(Vec::new()),
            official_model_contexts: Default::default(),
            official_model_order: Default::default(),
            fusion_profiles: Vec::new(),
            failover_routes: Vec::new(),
            disabled_routes: Vec::new(),
            route_order: Vec::new(),
            plugin_market_url: None,
            providers: vec![provider],
        },
    )
    .unwrap();
    fs::write(
        &claude_settings,
        r#"{"codex_mixin_managed":{"marker":"codex-mixin managed Claude Code"}}"#,
    )
    .unwrap();

    let mut child = common::tokio_cli(directory.path())
        .args(["start", "--bind", "127.0.0.1:0"])
        .env("CODEX_GATEWAY_CONFIG", &gateway_config_path)
        .env("CODEX_GATEWAY_RUNTIME_FILE", &runtime_path)
        .env("CODEX_HOME", directory.path().join("codex"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let runtime = wait_for_runtime(&runtime_path, &mut child).await;
    let stored = load_stored_config_from_path(&gateway_config_path)
        .unwrap()
        .unwrap();
    let client_key = stored
        .gateway_client_keys
        .claude
        .expect("startup must persist a Claude client key");
    let response = reqwest::Client::new()
        .get(format!("http://{}/v1/models", runtime.bind))
        .bearer_auth(client_key)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    child.kill().await.unwrap();
    child.wait().await.unwrap();
}

#[tokio::test]
async fn only_effective_same_bind_edits_publish_a_new_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join("config.json");
    let log = root.join("reload.log");
    let mut provider = ProviderPreset::Custom.create("fixture", "fixture-key");
    provider.model_source = ProviderModelSource::Static;
    provider.base_url = "http://127.0.0.1:9".into();
    provider.selected_models = vec!["before".into()];
    provider.cached_models = vec![ProviderModel {
        id: "before".into(),
        ..Default::default()
    }];
    let (warm_url, sends) = spawn_quota_warmup_upstream().await;
    let mut warm = ProviderPreset::Custom.create("warm", "fixture-key");
    warm.base_url = warm_url;
    warm.protocol = codex_mixin::provider::ProviderProtocol::OpenAiResponses;
    warm.api_path = "/v1/responses".into();
    warm.model_source = ProviderModelSource::Static;
    warm.selected_models = vec!["keep".into()];
    warm.cached_models = vec![ProviderModel {
        id: "keep".into(),
        ..Default::default()
    }];
    warm.cache_warmup = Some(codex_mixin::provider::CacheWarmupPolicy {
        enabled: true,
        interval_seconds: 240,
        max_duration_seconds: 1200,
    });
    save_stored_config_to_path(
        &path,
        &StoredGatewayConfig {
            providers: vec![provider, warm],
            gateway_api_key: Some("fixture-gateway-key".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut gateway = common::Gateway(
        common::tokio_cli(root)
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0", "--log-file"])
            .arg(&log)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let runtime = root.join("runtime.json");
    let address = wait_for_runtime(&runtime, &mut gateway.0).await.bind;
    let client = reqwest::Client::new();
    let models = || async {
        let doc: Value = client
            .get(format!("http://{address}/v1/models"))
            .bearer_auth("fixture-gateway-key")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        doc["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let warm_target = || async {
        let status: Value = client
            .get(format!("http://{address}/v1/warmup"))
            .bearer_auth("fixture-gateway-key")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        status["cache"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["provider_id"] == "warm")
            .cloned()
    };
    let requested = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth("fixture-gateway-key")
        .header("session-id", "warm-fixture")
        .json(&json!({"model":"keep-warm","input":"hello","stream":true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(requested.contains("response.completed"), "{requested}");
    let armed = warm_target()
        .await
        .expect("explicit real request arms its configured timer");
    assert!(armed["stored_bytes"].as_u64().unwrap() > 0);
    assert!(armed["next_due_at_ms"].is_number());
    let applied = || async {
        let stamp = fs::metadata(&path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        tokio::time::timeout(STARTUP_TIMEOUT, async {
            loop {
                if fs::read(&runtime)
                    .ok()
                    .and_then(|s| serde_json::from_slice::<Value>(&s).ok())
                    .is_some_and(|r| r["config_fingerprint"].as_u64() == Some(stamp))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("saved revision was not consumed");
    };
    assert!(models().await.contains(&"before-fixture".to_owned()));
    let mut stored = load_stored_config_from_path(&path).unwrap().unwrap();
    stored.providers[0].models_refreshed_at_ms = Some(42);
    save_stored_config_to_path(&path, &stored).unwrap();
    applied().await;
    assert_eq!(
        load_stored_config_from_path(&path)
            .unwrap()
            .unwrap()
            .providers[0]
            .models_refreshed_at_ms,
        Some(42)
    );
    assert!(
        !fs::read_to_string(&log)
            .unwrap()
            .contains("gateway state reloaded")
    );
    // A malformed file does not take the last valid router down.
    fs::write(&path, "{").unwrap();
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        while !fs::read_to_string(&log)
            .unwrap()
            .contains("could not apply gateway configuration")
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(models().await.contains(&"before-fixture".to_owned()));
    for id in ["second", "third"] {
        stored.providers[0].selected_models = vec![id.into()];
        stored.providers[0].cached_models[0].id = id.into();
        save_stored_config_to_path(&path, &stored).unwrap();
        applied().await;
        let ids = models().await;
        assert!(
            ids.contains(&format!("{id}-fixture")) && !ids.contains(&"before-fixture".to_owned())
        );
        let pending = warm_target()
            .await
            .expect("unrelated provider edit lost the opt-in cache timer");
        assert_eq!(
            pending["last_real_request_at_ms"],
            armed["last_real_request_at_ms"]
        );
        assert_eq!(pending["stored_bytes"], armed["stored_bytes"]);
        assert!(pending["next_due_at_ms"].is_number());
    }
    assert_eq!(
        fs::read_to_string(log)
            .unwrap()
            .matches("gateway state reloaded")
            .count(),
        2
    );
    stored.providers[1].cache_warmup = None;
    save_stored_config_to_path(&path, &stored).unwrap();
    applied().await;
    assert!(
        warm_target().await.is_none(),
        "obsolete replay must not survive a policy change"
    );
    assert_eq!(
        sends.lock().unwrap().len(),
        1,
        "only the explicit request reached the upstream"
    );
}

/// A `connect` command runs in its own process, so a key it mints or revokes
/// only reaches a running gateway by reload. Without that reload a client the
/// user just installed authenticates with the fresh key and gets
/// `401 unauthorized` until the gateway restarts.
#[cfg(feature = "client-auth")]
#[tokio::test]
async fn running_gateway_serves_a_rotated_client_key() {
    let directory = tempfile::tempdir().unwrap();
    let gateway_config_path = directory.path().join("gateway.json");
    let runtime_path = directory.path().join("runtime.json");
    let home = directory.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let mut provider = ProviderPreset::Custom.create("static", "upstream-key");
    provider.base_url = "http://127.0.0.1:9".to_owned();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["test-model".to_owned()];
    provider.cached_models = vec![ProviderModel {
        id: "test-model".to_owned(),
        ..ProviderModel::default()
    }];
    let stored_config = |key: &str| StoredGatewayConfig {
        cors_allowed_origins: StoredGatewayConfig::default().cors_allowed_origins,
        config_version: CONFIG_VERSION,
        gateway_bind: None,
        gateway_api_key: Some("gateway-key".to_owned()),
        gateway_api_keys: Vec::new(),
        gateway_client_keys: codex_mixin::gateway_access::GatewayClientKeys {
            claude: Some(key.to_owned()),
            ..Default::default()
        },
        compaction_secret: None,
        official_ech_fallback_reason: None,
        official_ech_proxy: false,
        provider_ech: Default::default(),
        official_selected_models: Some(Vec::new()),
        official_model_contexts: Default::default(),
        official_model_order: Default::default(),
        fusion_profiles: Vec::new(),
        failover_routes: Vec::new(),
        disabled_routes: Vec::new(),
        route_order: Vec::new(),
        plugin_market_url: None,
        context: Default::default(),
        default_openai_account: None,
        providers: vec![provider.clone()],
    };
    save_stored_config_to_path(&gateway_config_path, &stored_config("rotation-before")).unwrap();

    let mut child = common::tokio_cli(directory.path())
        .args(["start", "--bind", "127.0.0.1:0"])
        .env("CODEX_GATEWAY_CONFIG", &gateway_config_path)
        .env("CODEX_GATEWAY_RUNTIME_FILE", &runtime_path)
        .env("CODEX_HOME", directory.path().join("codex"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let runtime = wait_for_runtime(&runtime_path, &mut child).await;
    let endpoint = format!("http://{}/v1/model-benchmarks", runtime.bind);
    let client = reqwest::Client::new();
    let status = |key: &'static str| {
        let client = client.clone();
        let endpoint = endpoint.clone();
        async move {
            client
                .get(endpoint)
                .bearer_auth(key)
                .send()
                .await
                .map(|response| response.status())
        }
    };
    assert_eq!(
        status("rotation-before").await.unwrap(),
        reqwest::StatusCode::OK
    );

    save_stored_config_to_path(&gateway_config_path, &stored_config("rotation-after")).unwrap();

    tokio::time::timeout(Duration::from_secs(10), async {
        // The file watcher applies the newly committed key asynchronously.
        while !status("rotation-after")
            .await
            .is_ok_and(|code| code == reqwest::StatusCode::OK)
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the running gateway never served the rotated client key");
    assert_eq!(
        status("rotation-before").await.unwrap(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    child.kill().await.unwrap();
    child.wait().await.unwrap();
}

#[derive(Clone, Debug)]
struct QuotaWarmupRequest {
    body: Value,
    headers: HeaderMap,
}

type QuotaWarmupRequests = Arc<Mutex<Vec<QuotaWarmupRequest>>>;

fn quota_warmup_sse(model: &str) -> String {
    let event = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_quota_e2e",
            "model": model,
            "usage": {
                "input_tokens": 12,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 3
            }
        }
    });
    format!("data: {event}\n\ndata: [DONE]\n\n")
}

fn record_quota_warmup_body(
    requests: &QuotaWarmupRequests,
    headers: HeaderMap,
    body: String,
) -> String {
    let body: Value = serde_json::from_str(&body).expect("quota warmup body is JSON");
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .expect("quota warmup body has a model")
        .to_owned();
    requests
        .lock()
        .unwrap()
        .push(QuotaWarmupRequest { body, headers });
    model
}

fn quota_warmup_http_response(model: &str) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/event-stream")],
        quota_warmup_sse(model),
    )
        .into_response()
}

async fn record_quota_warmup_request(
    State(requests): State<QuotaWarmupRequests>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let model = record_quota_warmup_body(&requests, headers, body);
    quota_warmup_http_response(&model)
}

async fn spawn_quota_warmup_upstream() -> (String, QuotaWarmupRequests) {
    let requests = QuotaWarmupRequests::default();
    let app = Router::new()
        .route("/v1/responses", post(record_quota_warmup_request))
        .with_state(Arc::clone(&requests));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}"), requests)
}

#[derive(Clone)]
struct BlockingQuotaWarmupUpstream {
    requests: QuotaWarmupRequests,
    blocked_model: String,
    blocked: Arc<Notify>,
    release: Arc<Notify>,
}

struct BlockedQuotaWarmupUpstream {
    url: String,
    requests: QuotaWarmupRequests,
    blocked: Arc<Notify>,
    release: Arc<Notify>,
}

async fn record_blocking_quota_warmup_request(
    State(state): State<BlockingQuotaWarmupUpstream>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let model = record_quota_warmup_body(&state.requests, headers, body);
    if model == state.blocked_model {
        state.blocked.notify_one();
        state.release.notified().await;
    }
    quota_warmup_http_response(&model)
}

async fn spawn_blocking_quota_warmup_upstream(blocked_model: String) -> BlockedQuotaWarmupUpstream {
    let requests = QuotaWarmupRequests::default();
    let blocked = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let state = BlockingQuotaWarmupUpstream {
        requests: Arc::clone(&requests),
        blocked_model,
        blocked: Arc::clone(&blocked),
        release: Arc::clone(&release),
    };
    let app = Router::new()
        .route("/v1/responses", post(record_blocking_quota_warmup_request))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    BlockedQuotaWarmupUpstream {
        url: format!("http://{address}"),
        requests,
        blocked,
        release,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_drains_a_reply_but_a_stalled_upload_cannot_hold_the_gateway_open() {
    use tokio::io::AsyncWriteExt;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir_all(root.join("codex")).unwrap();
    fs::write(root.join("codex/auth.json"), "{}").unwrap();
    let upstream = spawn_blocking_quota_warmup_upstream("finish".into()).await;
    let mut provider = ProviderPreset::Custom.create("local", "fixture-key");
    provider.base_url = upstream.url;
    provider.protocol = codex_mixin::provider::ProviderProtocol::OpenAiResponses;
    provider.api_path = "/v1/responses".into();
    provider.model_source = ProviderModelSource::Static;
    provider.selected_models = vec!["finish".into()];
    provider.cached_models = vec![ProviderModel {
        id: "finish".into(),
        ..Default::default()
    }];
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: vec![provider],
            official_selected_models: Some(Vec::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut gateway = common::Gateway(
        common::tokio_cli(root)
            .args([
                "--no-tui",
                "service",
                "start",
                "--foreground",
                "--bind",
                "127.0.0.1:0",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let runtime = root.join("runtime.json");
    let address = wait_for_runtime(&runtime, &mut gateway.0).await.bind;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    let reply = tokio::spawn(
        client
            .post(format!("http://{address}/v1/responses"))
            .json(&json!({"model":"finish-local","input":"hello","stream":true}))
            .send(),
    );
    tokio::time::timeout(STARTUP_TIMEOUT, upstream.blocked.notified())
        .await
        .expect("the first request did not reach the loopback upstream");
    // A second client starts an ordinary POST but never finishes its upload.
    let mut stalled = tokio::net::TcpStream::connect(&address).await.unwrap();
    let partial = concat!(
        "POST /v1/responses HTTP/1.1\r\nHost: localhost\r\n",
        "Content-Type: application/json\r\nContent-Length: 32\r\n\r\n{"
    );
    stalled.write_all(partial.as_bytes()).await.unwrap();
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            let health: Value = client
                .get(format!("http://{address}/healthz"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if health["activity"]["active_requests"] == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both requests must be in flight before shutdown");

    codex_mixin::platform::send_process_signal(gateway.0.id().unwrap(), "TERM").unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while tokio::net::TcpStream::connect(&address).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("gateway kept accepting new connections during shutdown");
    upstream.release.notify_one();
    let body = reply
        .await
        .unwrap()
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("response.completed"), "{body}");
    let status = tokio::time::timeout(Duration::from_secs(8), gateway.0.wait())
        .await
        .expect("an unfinished request kept the foreground gateway alive")
        .unwrap();
    assert!(status.success());
    assert!(!runtime.exists());
    drop(stalled);
}

struct QuotaWarmupServer {
    address: std::net::SocketAddr,
    reload: Option<tokio::sync::watch::Sender<u64>>,
    task: Option<tokio::task::JoinHandle<anyhow::Result<ServeExit>>>,
}

impl QuotaWarmupServer {
    async fn start(config: GatewayConfig, gateway_key: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (reload, receiver) = tokio::sync::watch::channel(0);
        let task = tokio::spawn(serve_on_listener(config, listener, receiver));
        let server = Self {
            address,
            reload: Some(reload),
            task: Some(task),
        };
        let client = reqwest::Client::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let response = client
                    .get(format!("http://{address}/healthz"))
                    .bearer_auth(gateway_key)
                    .send()
                    .await;
                if response.is_ok_and(|response| response.status().is_success()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("quota warmup gateway did not become healthy");
        server
    }

    async fn stop(mut self) -> ServeExit {
        self.reload
            .take()
            .expect("quota warmup gateway was already stopped")
            .send(1)
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(10),
            self.task
                .take()
                .expect("quota warmup gateway was already stopped"),
        )
        .await
        .expect("quota warmup gateway did not stop")
        .expect("quota warmup gateway task panicked")
        .expect("quota warmup gateway failed")
    }
}

impl Drop for QuotaWarmupServer {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

struct QuotaAccountFile {
    path: std::path::PathBuf,
}

impl QuotaAccountFile {
    fn new(provider_id: &str) -> Self {
        let path = codex_mixin::platform::oauth::account_oauth_path(provider_id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"tokens":{"access_token":"quota-e2e-token","account_id":"account-1"}}"#,
        )
        .unwrap();
        Self { path }
    }
}

impl Drop for QuotaAccountFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn quota_e2e_nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{}-{nanos}", std::process::id())
}

fn configure_quota_default_provider(
    id: String,
    model: String,
    enabled: bool,
    local_time: String,
) -> ProviderDefinition {
    let mut provider = ProviderPreset::OpenAi.create(id, "");
    provider.enabled = enabled;
    provider.oauth = Some(ProviderOAuthBinding::new(
        OAuthCredentialSource::ExternalCodex,
        Some("account-1".to_owned()),
    ));
    provider.model_selection = ModelSelectionMode::Selected;
    provider.selected_models = vec![model.clone()];
    provider.cached_models = vec![ProviderModel {
        id: model.clone(),
        ..ProviderModel::default()
    }];
    provider.quota_warmup = Some(QuotaWarmupPolicy {
        enabled: true,
        local_times: vec![local_time],
        model: Some(model),
    });
    provider
}

fn configure_quota_named_provider(
    id: String,
    model: String,
    upstream: &str,
    local_time: String,
) -> ProviderDefinition {
    let mut provider = ProviderPreset::OpenAi.create(id, "named-quota-key");
    provider.oauth = Some(ProviderOAuthBinding::new(
        OAuthCredentialSource::Account,
        Some("account-1".to_owned()),
    ));
    provider.base_url = upstream.to_owned();
    provider.api_path = "/v1/responses".to_owned();
    provider.model_selection = ModelSelectionMode::Selected;
    provider.selected_models = vec![model.clone()];
    provider.cached_models = vec![ProviderModel {
        id: model.clone(),
        ..ProviderModel::default()
    }];
    provider.quota_warmup = Some(QuotaWarmupPolicy {
        enabled: true,
        local_times: vec![local_time],
        model: Some(model),
    });
    provider
}

fn quota_warmup_config(
    auth_path: std::path::PathBuf,
    official_upstream: &str,
    default_provider: ProviderDefinition,
    providers: Vec<ProviderDefinition>,
) -> GatewayConfig {
    GatewayConfig {
        default_openai_provider: Some(default_provider),
        default_openai_auth_path: Some(auth_path.clone()),
        context: Default::default(),
        bind: "127.0.0.1:0".parse().unwrap(),
        providers,
        official_responses_url: format!("{official_upstream}/v1/responses"),
        codex_auth_path: auth_path,
        gateway_api_key: Some("quota-e2e-gateway-key".to_owned()),
        gateway_api_keys: Vec::new(),
        cors_allowed_origins: StoredGatewayConfig::default().cors_allowed_origins,
        gateway_client_keys: codex_mixin::gateway_access::GatewayClientKeys::default(),
        accept_codex_oauth: true,
        official_ech_fallback_reason: None,
        official_ech_proxy: false,
        provider_ech: Default::default(),
        official_selected_models: None,
        default_max_tokens: 8192,
        default_context_window: 1_000_000,
        request_timeout: Duration::from_secs(10),
        thinking_mode: ThinkingMode::Off,
        enable_web_search_tool: false,
        web_search_tool_type: "web_search_20250305".to_owned(),
        web_search_max_uses: Some(3),
        fusion_profiles: Vec::new(),
        failover_routes: Vec::new(),
    }
}

async fn wait_for_warmup_requests(
    requests: &QuotaWarmupRequests,
    expected: usize,
) -> Vec<QuotaWarmupRequest> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let recorded = requests.lock().unwrap().clone();
            if recorded.len() >= expected {
                break recorded;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("scheduled quota warmup did not reach the fake upstream")
}

async fn warmup_quota_entries(
    client: &reqwest::Client,
    address: std::net::SocketAddr,
) -> Vec<Value> {
    let response = client
        .get(format!("http://{address}/v1/warmup"))
        .bearer_auth("quota-e2e-gateway-key")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    body["quota"].as_array().unwrap().clone()
}

async fn warmup_quota_status(
    client: &reqwest::Client,
    address: std::net::SocketAddr,
    provider_id: &str,
    local_slot: &str,
) -> Option<Value> {
    warmup_quota_entries(client, address)
        .await
        .into_iter()
        .find(|entry| entry["provider_id"] == provider_id && entry["local_slot"] == local_slot)
}

async fn warmup_provider_status(
    client: &reqwest::Client,
    address: std::net::SocketAddr,
    provider_id: &str,
) -> Option<Value> {
    warmup_quota_entries(client, address)
        .await
        .into_iter()
        .find(|entry| entry["provider_id"] == provider_id)
}

async fn wait_for_warmup_state(
    client: &reqwest::Client,
    address: std::net::SocketAddr,
    provider_id: &str,
    expected: &str,
) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(entry) = warmup_provider_status(client, address, provider_id).await {
                assert_ne!(entry["state"], "failed", "quota warmup failed: {entry}");
                if entry["state"] == expected {
                    break entry;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("quota warmup never reached {expected}"))
}

async fn wait_for_completed_warmup(
    client: &reqwest::Client,
    address: std::net::SocketAddr,
    provider_id: &str,
    local_slot: &str,
) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(entry) = warmup_quota_status(client, address, provider_id, local_slot).await
            {
                assert_ne!(entry["state"], "failed", "quota warmup failed: {entry}");
                if entry["state"] == "completed" {
                    break entry;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("quota warmup never reached completed")
}

async fn wait_for_usage(
    client: &reqwest::Client,
    address: std::net::SocketAddr,
    provider_id: &str,
    model_id: &str,
) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = client
                .get(format!("http://{address}/v1/usage"))
                .bearer_auth("quota-e2e-gateway-key")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let usage: Value = response.json().await.unwrap();
            if let Some(entry) =
                usage.as_array().unwrap().iter().find(|entry| {
                    entry["provider_id"] == provider_id && entry["model_id"] == model_id
                })
            {
                break entry.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("quota warmup usage was not recorded")
}

async fn align_to_start_of_warmup_minute() {
    loop {
        let second = Local::now().second();
        if second <= 30 {
            return;
        }
        tokio::time::sleep(Duration::from_secs(u64::from(60 - second))).await;
    }
}

async fn wait_for_warmup_minute_window() {
    let second = Local::now().second();
    if second > 50 {
        tokio::time::sleep(Duration::from_secs(u64::from(61 - second))).await;
    }
}

#[tokio::test]
async fn quota_warmup_runs_once_per_slot_for_official_and_named_openai() {
    align_to_start_of_warmup_minute().await;
    let now = Local::now();
    let local_time = now.format("%H:%M").to_string();
    let local_slot = now.format("%Y-%m-%dT%H:%M").to_string();
    let nonce = quota_e2e_nonce();
    let default_id = format!("quota-e2e-default-{nonce}");
    let named_id = format!("quota-e2e-named-{nonce}");
    let default_model = format!("quota-e2e-official-{nonce}");
    let named_model = format!("quota-e2e-named-{nonce}");

    let directory = tempfile::tempdir().unwrap();
    let auth_path = directory.path().join("auth.json");
    fs::write(
        &auth_path,
        r#"{"tokens":{"access_token":"quota-e2e-token","account_id":"account-1"}}"#,
    )
    .unwrap();
    let (upstream, requests) = spawn_quota_warmup_upstream().await;
    let default_provider = configure_quota_default_provider(
        default_id.clone(),
        default_model.clone(),
        true,
        local_time.clone(),
    );
    let named_provider = configure_quota_named_provider(
        named_id.clone(),
        named_model.clone(),
        &upstream,
        local_time,
    );
    let named_account = QuotaAccountFile::new(&named_id);
    let config = quota_warmup_config(auth_path, &upstream, default_provider, vec![named_provider]);

    let server = QuotaWarmupServer::start(config.clone(), "quota-e2e-gateway-key").await;
    let client = reqwest::Client::new();
    let recorded = wait_for_warmup_requests(&requests, 2).await;
    assert_eq!(
        recorded.len(),
        2,
        "each scheduled provider warmup runs once"
    );

    let official = recorded
        .iter()
        .find(|request| request.body["model"] == default_model)
        .expect("default provider used the official stream");
    assert_eq!(official.body["stream"], true);
    assert_eq!(official.body["store"], false);
    assert_eq!(
        official
            .headers
            .get(header::AUTHORIZATION)
            .unwrap()
            .to_str()
            .unwrap(),
        "Bearer quota-e2e-token"
    );
    assert_eq!(
        official
            .headers
            .get("chatgpt-account-id")
            .unwrap()
            .to_str()
            .unwrap(),
        "account-1"
    );

    let named = recorded
        .iter()
        .find(|request| request.body["model"] == named_model)
        .expect("named provider used the provider stream");
    assert_eq!(named.body["stream"], true);
    assert_eq!(named.body["store"], false);
    assert_eq!(
        named
            .headers
            .get(header::AUTHORIZATION)
            .unwrap()
            .to_str()
            .unwrap(),
        "Bearer quota-e2e-token"
    );
    assert_eq!(
        named
            .headers
            .get("chatgpt-account-id")
            .unwrap()
            .to_str()
            .unwrap(),
        "account-1"
    );

    let default_status =
        wait_for_completed_warmup(&client, server.address, &default_id, &local_slot).await;
    assert_eq!(default_status["model"], default_model);
    assert!(default_status["error"].is_null());
    let named_status =
        wait_for_completed_warmup(&client, server.address, &named_id, &local_slot).await;
    assert_eq!(named_status["model"], named_model);

    let official_usage = wait_for_usage(&client, server.address, "official", &default_model).await;
    assert_eq!(official_usage["request_count"], 1);
    assert_eq!(official_usage["input_tokens"], 12);
    assert_eq!(official_usage["output_tokens"], 3);
    let named_usage = wait_for_usage(&client, server.address, &named_id, &named_model).await;
    assert_eq!(named_usage["request_count"], 1);
    assert_eq!(named_usage["input_tokens"], 12);
    assert_eq!(named_usage["output_tokens"], 3);

    tokio::time::sleep(Duration::from_secs(16)).await;
    assert_eq!(
        requests.lock().unwrap().len(),
        2,
        "a later scheduler tick in the same slot must not send again"
    );
    let default_status =
        wait_for_completed_warmup(&client, server.address, &default_id, &local_slot).await;
    assert_eq!(default_status["state"], "completed");

    assert_eq!(server.stop().await, ServeExit::Reload);
    assert_eq!(
        Local::now().format("%Y-%m-%dT%H:%M").to_string(),
        local_slot
    );

    let restarted = QuotaWarmupServer::start(config, "quota-e2e-gateway-key").await;
    assert_eq!(
        Local::now().format("%Y-%m-%dT%H:%M").to_string(),
        local_slot,
        "restart dedupe must be checked in the original warmup slot"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        requests.lock().unwrap().len(),
        2,
        "restarting in the same slot must reuse the persisted claim"
    );
    let restarted_status =
        wait_for_completed_warmup(&client, restarted.address, &default_id, &local_slot).await;
    assert_eq!(restarted_status["state"], "completed");
    let restarted_usage =
        wait_for_usage(&client, restarted.address, "official", &default_model).await;
    assert_eq!(restarted_usage["request_count"], 1);
    assert_eq!(restarted.stop().await, ServeExit::Reload);
    drop(named_account);
}

#[tokio::test]
async fn quota_warmup_runs_accounts_concurrently() {
    wait_for_warmup_minute_window().await;
    let local_time = Local::now().format("%H:%M").to_string();
    let nonce = quota_e2e_nonce();
    let default_id = format!("quota-e2e-blocked-default-{nonce}");
    let named_id = format!("quota-e2e-before-release-{nonce}");
    let default_model = format!("quota-e2e-blocked-official-{nonce}");
    let named_model = format!("quota-e2e-before-release-{nonce}");

    let directory = tempfile::tempdir().unwrap();
    let auth_path = directory.path().join("auth.json");
    fs::write(
        &auth_path,
        r#"{"tokens":{"access_token":"quota-e2e-token","account_id":"account-1"}}"#,
    )
    .unwrap();
    let upstream = spawn_blocking_quota_warmup_upstream(default_model.clone()).await;
    let default_provider = configure_quota_default_provider(
        default_id.clone(),
        default_model.clone(),
        true,
        local_time.clone(),
    );
    let named_provider = configure_quota_named_provider(
        named_id.clone(),
        named_model.clone(),
        &upstream.url,
        local_time,
    );
    let named_account = QuotaAccountFile::new(&named_id);
    let mut config = quota_warmup_config(
        auth_path,
        &upstream.url,
        default_provider,
        vec![named_provider],
    );
    config.request_timeout = Duration::from_secs(30);

    let server = QuotaWarmupServer::start(config, "quota-e2e-gateway-key").await;
    let client = reqwest::Client::new();
    tokio::time::timeout(Duration::from_secs(5), upstream.blocked.notified())
        .await
        .expect("default warmup did not reach the fake upstream");
    tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_warmup_requests(&upstream.requests, 2),
    )
    .await
    .expect("named warmup was serialized behind the blocked default account");

    let default_status = warmup_provider_status(&client, server.address, &default_id)
        .await
        .expect("blocked default warmup was not recorded");
    assert_eq!(default_status["state"], "attempting");

    let named_status = tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_warmup_state(&client, server.address, &named_id, "completed"),
    )
    .await
    .expect("named warmup did not complete while the default account was blocked");
    assert_eq!(named_status["model"], named_model);
    let named_usage = tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_usage(&client, server.address, &named_id, &named_model),
    )
    .await
    .expect("named warmup usage was not recorded before the default account was released");
    assert_eq!(named_usage["request_count"], 1);
    assert_eq!(named_usage["input_tokens"], 12);
    assert_eq!(named_usage["output_tokens"], 3);

    upstream.release.notify_one();
    let default_status =
        wait_for_warmup_state(&client, server.address, &default_id, "completed").await;
    assert_eq!(default_status["model"], default_model);
    let default_usage = wait_for_usage(&client, server.address, "official", &default_model).await;
    assert_eq!(default_usage["request_count"], 1);
    assert_eq!(default_usage["input_tokens"], 12);
    assert_eq!(default_usage["output_tokens"], 3);
    assert_eq!(upstream.requests.lock().unwrap().len(), 2);

    assert_eq!(server.stop().await, ServeExit::Reload);
    drop(named_account);
}

#[tokio::test]
async fn quota_warmup_shutdown_persists_cancelled_inflight() {
    wait_for_warmup_minute_window().await;
    let now = Local::now();
    let local_time = now.format("%H:%M").to_string();
    let unmatched = format!("{:02}:{:02}", (now.hour() + 12) % 24, now.minute());
    let nonce = quota_e2e_nonce();
    let provider_id = format!("quota-e2e-cancelled-{nonce}");
    let model = format!("quota-e2e-cancelled-model-{nonce}");

    let directory = tempfile::tempdir().unwrap();
    let auth_path = directory.path().join("auth.json");
    fs::write(
        &auth_path,
        r#"{"tokens":{"access_token":"quota-e2e-token","account_id":"account-1"}}"#,
    )
    .unwrap();
    let upstream = spawn_blocking_quota_warmup_upstream(model.clone()).await;
    let provider =
        configure_quota_default_provider(provider_id.clone(), model.clone(), true, local_time);
    let mut config = quota_warmup_config(auth_path, &upstream.url, provider, Vec::new());
    config.request_timeout = Duration::from_secs(30);

    let server = QuotaWarmupServer::start(config.clone(), "quota-e2e-gateway-key").await;
    let client = reqwest::Client::new();
    tokio::time::timeout(Duration::from_secs(5), upstream.blocked.notified())
        .await
        .expect("default warmup did not reach the fake upstream");
    let inflight = warmup_provider_status(&client, server.address, &provider_id)
        .await
        .expect("inflight warmup was not recorded");
    assert_eq!(inflight["state"], "attempting");

    assert_eq!(server.stop().await, ServeExit::Reload);
    upstream.release.notify_one();
    assert_eq!(upstream.requests.lock().unwrap().len(), 1);

    let mut readback_config = config;
    readback_config
        .default_openai_provider
        .as_mut()
        .unwrap()
        .quota_warmup
        .as_mut()
        .unwrap()
        .local_times = vec![unmatched];
    let readback = QuotaWarmupServer::start(readback_config, "quota-e2e-gateway-key").await;
    let cancelled =
        wait_for_warmup_state(&client, readback.address, &provider_id, "cancelled").await;
    assert!(cancelled["error"].is_string());
    assert_eq!(readback.stop().await, ServeExit::Reload);
}

#[tokio::test]
async fn quota_warmup_skips_disabled_and_unmatched_schedules() {
    align_to_start_of_warmup_minute().await;
    let nonce = quota_e2e_nonce();
    let local_time = Local::now().format("%H:%M").to_string();
    let unmatched = format!(
        "{:02}:{:02}",
        (Local::now().hour() + 12) % 24,
        Local::now().minute()
    );
    let directory = tempfile::tempdir().unwrap();
    let auth_path = directory.path().join("auth.json");
    fs::write(
        &auth_path,
        r#"{"tokens":{"access_token":"quota-e2e-token","account_id":"account-1"}}"#,
    )
    .unwrap();
    let (upstream, requests) = spawn_quota_warmup_upstream().await;

    let disabled = configure_quota_default_provider(
        format!("quota-e2e-disabled-{nonce}"),
        format!("quota-e2e-disabled-model-{nonce}"),
        false,
        local_time.clone(),
    );
    let disabled_server = QuotaWarmupServer::start(
        quota_warmup_config(auth_path.clone(), &upstream, disabled, Vec::new()),
        "quota-e2e-gateway-key",
    )
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        requests.lock().unwrap().is_empty(),
        "a disabled default provider must not warm up"
    );
    assert_eq!(disabled_server.stop().await, ServeExit::Reload);

    let unmatched_provider = configure_quota_default_provider(
        format!("quota-e2e-unmatched-{nonce}"),
        format!("quota-e2e-unmatched-model-{nonce}"),
        true,
        unmatched,
    );
    let unmatched_server = QuotaWarmupServer::start(
        quota_warmup_config(auth_path, &upstream, unmatched_provider, Vec::new()),
        "quota-e2e-gateway-key",
    )
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        requests.lock().unwrap().is_empty(),
        "a schedule outside the local minute must not warm up"
    );
    assert_eq!(unmatched_server.stop().await, ServeExit::Reload);
}
