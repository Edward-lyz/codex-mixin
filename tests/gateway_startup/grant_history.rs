use super::*;
use axum::Json;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{Datelike, Utc};
use codex_mixin::provider::ProviderProtocol;
use futures_util::{SinkExt, StreamExt};
use ring::digest::{SHA256, digest};
use rusqlite::{Connection, OpenFlags};
use std::net::SocketAddr;
use std::path::Path;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

const MODEL: &str = "sample-history";
const THREAD: &str = "fixture-private-history-thread";
const INPUT: &str = "fixture-private-prompt-for-the-history-database";
const INVALID_KEY: &str = "sk-invalid-fixture-grant";
const UPSTREAM_KEY: &str = "fixture-upstream-grant";

async fn keys(root: &Path, args: &[&str]) -> Value {
    let output = common::tokio_cli(root)
        .args(["--no-tui", "config", "keys"])
        .args(args)
        .arg("--json")
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn start_gateway(root: &Path) -> (common::Gateway, String) {
    launch(root, common::tokio_cli(root)).await
}

async fn launch(root: &Path, mut command: tokio::process::Command) -> (common::Gateway, String) {
    let mut gateway = common::Gateway(
        command
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let runtime = wait_for_runtime(&root.join("runtime.json"), &mut gateway.0).await;
    (gateway, format!("http://{}", runtime.bind))
}

fn configure_provider(config: &Path, upstream: SocketAddr) {
    let mut provider = ProviderPreset::Custom.create("history", UPSTREAM_KEY);
    provider.base_url = format!("http://{upstream}");
    provider.api_path = "/v1/responses".into();
    provider.protocol = ProviderProtocol::OpenAiResponses;
    provider.model_source = ProviderModelSource::Static;
    provider.model_selection = ModelSelectionMode::All;
    provider.cached_models = vec![ProviderModel {
        id: "sample".into(),
        ..Default::default()
    }];
    save_stored_config_to_path(
        config,
        &StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();
}

fn bodies(path: &Path) -> Vec<Vec<u8>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.prepare("SELECT body FROM history ORDER BY body")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn body_id(body: &[u8]) -> String {
    let hash = digest(&SHA256, body);
    format!(
        "{:016x}",
        u64::from_be_bytes(hash.as_ref()[..8].try_into().unwrap())
    )
}

async fn completed(response: reqwest::Response, expected_ack: &str) {
    let response = response.error_for_status().unwrap();
    assert_eq!(response.headers()["x-mixin-base-ack"], expected_ack);
    assert_eq!(response.headers()["x-mixin-splice"], "1");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["id"], "resp_history_fixture");
}

fn delta_missed(response: reqwest::Response) {
    assert_eq!(response.status(), StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(response.headers()["x-mixin-delta-miss"], "1");
}

fn http_turn(
    client: &reqwest::Client,
    base: &str,
    key: &str,
    thread: &str,
    body: &Value,
) -> reqwest::RequestBuilder {
    client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(key)
        .header("thread-id", thread)
        .json(body)
}

type TestSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_socket(base: &str, key: &str, thread: &str) -> TestSocket {
    let mut request = format!("{}/v1/responses", base.replacen("http://", "ws://", 1))
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {key}").parse().unwrap(),
    );
    request
        .headers_mut()
        .insert("thread-id", thread.parse().unwrap());
    tokio::time::timeout(STARTUP_TIMEOUT, tokio_tungstenite::connect_async(request))
        .await
        .unwrap()
        .unwrap()
        .0
}

async fn socket_events(socket: &mut TestSocket, mut body: Value) -> Vec<Value> {
    body["type"] = json!("response.create");
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        socket
            .send(Message::Text(body.to_string().into()))
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(frame) = socket.next().await {
            if let Message::Text(frame) = frame.unwrap() {
                let event: Value = serde_json::from_str(frame.as_str()).unwrap();
                let terminal = matches!(
                    event["type"].as_str(),
                    Some("response.completed" | "response.failed" | "error")
                );
                events.push(event);
                if terminal {
                    break;
                }
            }
        }
        events
    })
    .await
    .unwrap()
}

async fn stream_turn(
    client: &reqwest::Client,
    base: &str,
    key: &str,
    thread: &str,
    websocket: bool,
    mut body: Value,
) -> Value {
    let events: Vec<Value> = if websocket {
        let mut socket = connect_socket(base, key, thread).await;
        socket_events(&mut socket, body).await
    } else {
        body["stream"] = json!(true);
        let mut request = http_turn(client, base, key, thread, &body);
        if body["client_metadata"]["ws_request_header_x_openai_internal_codex_responses_lite"]
            == "true"
        {
            request = request.header("x-openai-internal-codex-responses-lite", "true");
        }
        request
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    };
    let completed = events
        .last()
        .filter(|event| event["type"] == "response.completed")
        .unwrap_or_else(|| panic!("turn did not complete: {events:?}"));
    let id = &completed["response"]["id"];
    assert!(
        events
            .iter()
            .any(|event| { event["type"] == "response.created" && &event["response"]["id"] == id })
    );
    completed["response"].clone()
}

#[tokio::test]
async fn installed_cli_upgrades_legacy_context_with_one_full_resend() {
    exercise_context_upgrade(false).await;
}

#[tokio::test]
async fn pre_upgrade_revocation_does_not_transfer_context_to_the_remaining_key() {
    exercise_context_upgrade(true).await;
}

async fn exercise_context_upgrade(revoke_before_upgrade: bool) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config = root.join("config.json");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    configure_provider(&config, listener.local_addr().unwrap());
    let mut stored = load_stored_config_from_path(&config).unwrap().unwrap();
    stored.context.enabled = true;
    save_stored_config_to_path(&config, &stored).unwrap();
    let key = keys(root, &["create", "--name", "existing"]).await;
    let owner = key["key"].as_str().unwrap();
    let remaining = if revoke_before_upgrade {
        Some(keys(root, &["create", "--name", "remaining"]).await)
    } else {
        None
    };
    let requests = Arc::new(Mutex::new(Vec::new()));
    let observed = requests.clone();
    let vendor = Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| {
        let n = {
            let mut seen = observed.lock().unwrap();
            seen.push(body);
            seen.len()
        };
        async move {
            let response = json!({"id":format!("resp_upgrade_{n}"),"object":"response",
                "status":"completed","model":"sample","output":[{
                    "type":"message","id":format!("msg_upgrade_{n}"),"role":"assistant",
                    "status":"completed","content":[{"type":"output_text","text":format!("reply-{n}")}]
                }]});
            let event = json!({"type":"response.completed","response":response});
            ([(header::CONTENT_TYPE, "text/event-stream")],format!("data: {event}\n\n"))
        }
    }));
    let upstream_task = tokio::spawn(async move { axum::serve(listener, vendor).await.unwrap() });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    seed_pre_grant_archive(root, owner, &client).await;
    if let Some(remaining) = remaining {
        let id = key["id"].as_str().unwrap();
        assert_eq!(keys(root, &["revoke", id]).await["revoked"], id);
        let (_gateway, base) = start_gateway(root).await;
        let denied = http_turn(
            &client,
            &base,
            remaining["key"].as_str().unwrap(),
            THREAD,
            &upgrade_request(3),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
        assert_eq!(requests.lock().unwrap().len(), 2);
        return upstream_task.abort();
    }
    check_upgraded_gateway(root, owner, client).await;
    let seen = requests.lock().unwrap();
    assert_eq!(seen.len(), 4);
    for (offset, body) in seen.iter().enumerate().skip(2) {
        assert!(body.get("previous_response_id").is_none());
        let actual = body["input"].to_string();
        for n in 1..=offset {
            assert_eq!(
                actual.matches(&format!("question-{n}")).count(),
                1,
                "{actual}"
            );
            assert_eq!(actual.matches(&format!("reply-{n}")).count(), 1, "{actual}");
        }
    }
    upstream_task.abort();
}

fn upgrade_request(n: usize) -> Value {
    let mut body = json!({"model":MODEL,"stream":true,"input":[{
        "type":"message","role":"user","content":[{"type":"input_text","text":format!("question-{n}")}]
    }]});
    if n > 1 {
        body["previous_response_id"] = json!(format!("resp_upgrade_{}", n - 1));
    }
    body
}

async fn seed_pre_grant_archive(root: &Path, owner: &str, client: &reqwest::Client) {
    // For a cross-version run point this at the CLI built from pre-grant main.
    // Single-binary CI retains Context but removes the fixture's new ledger.
    let old = std::env::var_os("MIXIN_TEST_PRE_GRANT_CLI");
    let command = old.as_ref().map_or_else(
        || common::tokio_cli(root),
        |binary| common::tokio_cli_from(root, binary),
    );
    let (mut previous, base) = launch(root, command).await;
    for n in 1..=2 {
        let result = http_turn(client, &base, owner, THREAD, &upgrade_request(n))
            .send()
            .await
            .unwrap();
        let status = result.status();
        let text = result.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "old turn {n}: {text}");
        assert!(text.contains(&format!("resp_upgrade_{n}")));
    }
    previous.0.kill().await.unwrap();
    let db = Connection::open_with_flags(root.join("context.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    let stored: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM responses WHERE response_id='resp_upgrade_2'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, 1);
    if old.is_none() {
        fs::remove_dir_all(root.join("config.json").with_added_extension("history")).unwrap();
    }
}

async fn check_upgraded_gateway(root: &Path, owner: &str, client: reqwest::Client) {
    let (mut upgraded, base) = start_gateway(root).await;
    for (thread, id) in [
        (THREAD, "resp_upgrade_2"),
        ("another-thread", "resp_upgrade_2"),
        (THREAD, "resp_unknown"),
    ] {
        let mut body = upgrade_request(3);
        body["previous_response_id"] = json!(id);
        let denied = http_turn(&client, &base, owner, thread, &body)
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
        assert!(
            denied
                .text()
                .await
                .unwrap()
                .contains("Resend the full input without previous_response_id")
        );
    }
    // The original client owns the prefix. Replay it once without the
    // unbound ID, then resume using only the new grant's completed result.
    let mut full = upgrade_request(1);
    let input = full["input"].as_array_mut().unwrap();
    for n in 1..=2 {
        input.push(
            json!({"type":"message","id":format!("msg_upgrade_{n}"),"role":"assistant",
            "status":"completed","content":[{"type":"output_text","text":format!("reply-{n}")}]}),
        );
        input.push(upgrade_request(n + 1)["input"][0].take());
    }
    let result = http_turn(&client, &base, owner, THREAD, &full)
        .send()
        .await
        .unwrap();
    let status = result.status();
    let text = result.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "upgrade: {text}");
    assert!(text.contains("resp_upgrade_3"));
    upgraded.0.kill().await.unwrap();
    let other = keys(root, &["create", "--name", "new"]).await;
    let (_reopened, base) = start_gateway(root).await;
    for n in [3, 4] {
        let denied = http_turn(
            &client,
            &base,
            other["key"].as_str().unwrap(),
            THREAD,
            &upgrade_request(n),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    }
    let result = http_turn(&client, &base, owner, THREAD, &upgrade_request(4))
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), StatusCode::OK);
    assert!(result.text().await.unwrap().contains("resp_upgrade_4"));
}

#[tokio::test]
async fn gateway_response_history_resumes_across_http_and_websocket() {
    const EMPTY_OUTPUT: &str = "finish without output";
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    configure_provider(&root.join("config.json"), listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let observed = requests.clone();
    let vendor = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let turn = {
                let mut requests = observed.lock().unwrap();
                requests.push(body.clone());
                requests.len()
            };
            async move {
                let id = format!("resp_transport_{turn}");
                let output = if body["input"][0]["content"][0]["text"] == EMPTY_OUTPUT {
                    json!([])
                } else {
                    json!([{"type":"message","role":"assistant","status":"completed", "id":format!("msg_transport_{turn}"),
                        "content":[{"type":"output_text","text":format!("reply to {id}")}]}])
                };
                let created = json!({"type":"response.created","response":{"object":"response","id":id,
                    "status":"in_progress","model":body["model"],"output":[]}});
                let completed = json!({"type":"response.completed","response":{"object":"response","id":id,
                    "status":"completed","model":body["model"],"output":output}});
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {created}\n\ndata: {completed}\n\n"),
                )
            }
        }),
    );
    let upstream_task = tokio::spawn(async move { axum::serve(listener, vendor).await.unwrap() });

    let owner = keys(root, &["create", "--name", "continuation-owner"]).await;
    let other = keys(root, &["create", "--name", "other-key"]).await;
    let owner = owner["key"].as_str().unwrap();
    let other = other["key"].as_str().unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    let user = |text: &str| {
        json!({"type":"message","role":"user",
        "content":[{"type":"input_text","text":text}]})
    };
    let cases = [
        (false, false, "http to http"),
        (false, true, "http to websocket"),
        (true, false, "websocket to http"),
        (true, true, "websocket to websocket"),
        (false, false, EMPTY_OUTPUT),
        (true, true, EMPTY_OUTPUT),
    ];
    let (mut gateway, base) = start_gateway(root).await;
    let malformed = client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(owner)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_ENCODING, "gzip")
        .body("invalid gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    let mut responses = Vec::new();
    for (from_websocket, _, thread) in cases {
        let response = stream_turn(
            &client,
            &base,
            owner,
            thread,
            from_websocket,
            json!({"model":MODEL,"input":[user(thread)]}),
        )
        .await;
        assert_eq!(
            response["output"].as_array().unwrap().is_empty(),
            thread == EMPTY_OUTPUT
        );
        responses.push(response);
    }

    // Reopen the real gateway and use a fresh client socket for every WS turn.
    gateway.0.kill().await.unwrap();
    let (_gateway, base) = start_gateway(root).await;
    for ((_, to_websocket, thread), previous) in cases.into_iter().zip(responses) {
        let next = format!("next after {thread}");
        let follow =
            json!({"model":MODEL,"previous_response_id":previous["id"],"input":[user(&next)]});
        let denied = http_turn(&client, &base, other, thread, &follow)
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
        let reply = stream_turn(&client, &base, owner, thread, to_websocket, follow).await;
        assert_ne!(reply["id"], previous["id"]);

        let seen = requests.lock().unwrap();
        let upstream = seen.last().unwrap();
        assert!(upstream.get("previous_response_id").is_none());
        let items = upstream["input"].as_array().unwrap();
        let actual: Vec<_> = items
            .iter()
            .map(|item| {
                (
                    item["role"].as_str().unwrap(),
                    item["content"][0]["text"].as_str().unwrap(),
                )
            })
            .collect();
        let mut expected = vec![("user", thread)];
        if thread != EMPTY_OUTPUT {
            expected.push((
                "assistant",
                previous["output"][0]["content"][0]["text"]
                    .as_str()
                    .unwrap(),
            ));
        }
        expected.push(("user", &next));
        assert_eq!(actual, expected, "{thread}");
    }
    assert_eq!(requests.lock().unwrap().len(), cases.len() * 2);
    // Cross the native 8 MiB spill boundary without a Content-Length. The
    // gateway must preserve both sides of the split and skip the snapshot.
    let chunks = futures_util::stream::iter([
        Ok::<_, std::io::Error>(format!(r#"{{"model":"{MODEL}","input":"#)),
        Ok(" ".repeat(8 * 1024 * 1024)),
        Ok(r#""large chunked request","stream":true}"#.to_owned()),
    ]);
    let large = client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(owner)
        .header(header::CONTENT_TYPE, "application/json")
        .body(reqwest::Body::wrap_stream(chunks))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(!large.headers().contains_key("x-mixin-base-ack"));
    assert!(large.text().await.unwrap().contains("response.completed"));
    assert_eq!(
        requests.lock().unwrap().last().unwrap()["input"],
        "large chunked request"
    );
    upstream_task.abort();
}

#[tokio::test]
async fn gateway_request_history_is_encrypted_persistent_and_revoked_per_grant() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let observed = inputs.clone();
    let vendor = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            assert!(body["previous_response_id"].is_null());
            observed.lock().unwrap().push(body["input"].clone());
            async move {
                let mut response = json!({"id":"resp_history_fixture","object":"response",
                    "status":"completed","model":body["model"],"output":[]});
                if body["input"] == "first question" || body["input"].is_array() {
                    response["id"] = json!(if body["input"].is_array() {
                        "resp_second"
                    } else {
                        "resp_first"
                    });
                    response["output"] = json!([{"type":"message","role":"assistant",
                        "content":[{"type":"output_text","text":"fixture-private-reply"}]}]);
                }
                if body["stream"] == true {
                    let event = json!({"type":"response.completed","response":response});
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        format!("data: {event}\n\n"),
                    )
                        .into_response()
                } else {
                    Json(response).into_response()
                }
            }
        }),
    );
    let upstream_task = tokio::spawn(async move { axum::serve(listener, vendor).await.unwrap() });

    let config = root.join("config.json");
    configure_provider(&config, upstream);
    let ordinary = keys(root, &["create", "--name", "ordinary"]).await;
    let limited = keys(root, &["create", "--name", "limited", "--model", MODEL]).await;
    let ordinary_key = ordinary["key"].as_str().unwrap();
    let limited_key = limited["key"].as_str().unwrap();
    let (mut gateway, base) = start_gateway(root).await;

    let history = config.with_added_extension("history");
    let fingerprint = URL_SAFE_NO_PAD.encode(digest(&SHA256, ordinary_key.as_bytes()));
    let limited_db = history.join(format!("{}.sqlite3", limited["id"].as_str().unwrap()));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    // Use the same thread and request in both grants, above the history size threshold.
    let input = INPUT.repeat(64);
    let raw = json!({"model":MODEL,"input":input,"stream":false}).to_string();
    let start = raw.find(INPUT).unwrap();
    let addition = "continued-";
    let next = format!("{}{addition}{}", &raw[..start], &raw[start..]);
    let id = body_id(raw.as_bytes());
    let next_id = body_id(next.as_bytes());
    let mut delta = Vec::new();
    delta.extend_from_slice(&(start as u32).to_be_bytes());
    delta.extend_from_slice(&((raw.len() - start) as u32).to_be_bytes());
    delta.extend_from_slice(&zstd::bulk::compress(addition.as_bytes(), 1).unwrap());

    let request = |base: &str, mount: &str, key: &str| {
        client
            .post(format!("{base}{mount}/v1/responses"))
            .header(header::CONTENT_TYPE, "application/json")
            .header("thread-id", THREAD)
            .bearer_auth(key)
    };
    let plain =
        |base: &str, mount: &str, key: &str| request(base, mount, key).body(raw.clone()).send();
    let resume = |base: &str, mount: &str, key: &str| {
        request(base, mount, key)
            .header("x-mixin-body-enc", "zstd-splice")
            .header("x-mixin-body-base", &id)
            .header("x-mixin-body-id", &next_id)
            .body(delta.clone())
            .send()
    };
    assert_eq!(
        plain(&base, "/mixin", INVALID_KEY).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(inputs.lock().unwrap().is_empty());
    assert!(fs::read_dir(&history).map_or_else(
        |error| error.kind() == std::io::ErrorKind::NotFound,
        |mut entries| entries.next().is_none()
    ));

    completed(plain(&base, "", ordinary_key).await.unwrap(), &id).await;
    let ordinary_db = fs::read_dir(&history)
        .unwrap()
        .find_map(|file| {
            let file = file.unwrap();
            let name = file.file_name();
            let name = name.to_str().unwrap();
            (name.starts_with("key-") && name.ends_with(".sqlite3")).then(|| file.path())
        })
        .unwrap();
    assert_ne!(
        ordinary_db,
        history.join(format!("key-{fingerprint}.sqlite3"))
    );
    let ordinary_bodies = bodies(&ordinary_db);
    assert_eq!(ordinary_bodies.len(), 2);
    assert!(!limited_db.exists());
    delta_missed(resume(&base, "", limited_key).await.unwrap());
    assert_eq!(inputs.lock().unwrap().len(), 1);

    completed(plain(&base, "/mixin", limited_key).await.unwrap(), &id).await;
    let limited_bodies = bodies(&limited_db);
    assert_eq!(limited_bodies.len(), 2);
    assert_ne!(ordinary_bodies, limited_bodies);
    assert_eq!(bodies(&ordinary_db), ordinary_bodies);

    let first = request(&base, "", ordinary_key)
        .json(&json!({"model":MODEL, "input":"first question","stream":true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(first.contains("resp_first"));
    gateway.0.kill().await.unwrap();
    let (mut restarted, base) = start_gateway(root).await;
    completed(resume(&base, "", ordinary_key).await.unwrap(), &next_id).await;
    completed(
        resume(&base, "/mixin", limited_key).await.unwrap(),
        &next_id,
    )
    .await;
    let continued = format!("{addition}{input}");
    assert_eq!(
        *inputs.lock().unwrap(),
        [
            json!(input),
            json!(input),
            json!("first question"),
            json!(continued),
            json!(continued)
        ]
    );
    // The raw provider must never be asked to resolve a foreign response ID.
    let follow = json!({"model": MODEL, "previous_response_id":"resp_first", "input":"next", "stream": false});
    let foreign = request(&base, "/mixin", limited_key)
        .json(&follow)
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), StatusCode::BAD_REQUEST);
    // A native body larger than the 16 MiB snapshot limit must not send an
    // unresolved response id to a provider that shares the upstream account.
    let oversized = request(&base, "/mixin", limited_key)
        .json(&json!({"model":MODEL,"input":"x".repeat(16 * 1024 * 1024),
            "previous_response_id":"resp_first","stream":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(oversized.status(), StatusCode::BAD_REQUEST);
    let reply: Value = request(&base, "", ordinary_key)
        .json(&follow)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["id"], "resp_second");
    request(&base, "", ordinary_key)
        .json(&json!({"model":MODEL,"previous_response_id":"resp_second","input":"last","stream":false}))
        .send().await.unwrap().error_for_status().unwrap().bytes().await.unwrap();
    {
        let seen = inputs.lock().unwrap();
        let prefix = seen[5].as_array().unwrap();
        let last = seen[6].as_array().unwrap();
        assert_eq!(prefix[0]["content"], "first question");
        assert_eq!(prefix[1]["content"][0]["text"], "fixture-private-reply");
        assert_eq!(prefix[2]["content"], "next");
        assert!(last.starts_with(prefix));
        assert_eq!(last[4]["content"], "last");
    }
    let compacted: Value = request(&base, "", ordinary_key)
        .json(&json!({"model":MODEL, "previous_response_id":"resp_first",
            "input":[{"type":"compaction_trigger"}],"stream":false}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(compacted["output"][0]["type"], "compaction");
    request(&base, "", ordinary_key)
        .json(
            &json!({"model":MODEL, "previous_response_id":compacted["id"],
            "input":"after checkpoint","stream":false}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(
        inputs
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        "after checkpoint"
    );

    for path in fs::read_dir(&history).unwrap() {
        let contents = fs::read(path.unwrap().path()).unwrap();
        for secret in [
            INPUT,
            "fixture-private-reply",
            THREAD,
            ordinary_key,
            limited_key,
            INVALID_KEY,
            UPSTREAM_KEY,
        ] {
            assert!(
                !contents
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "a history file contains unencrypted private material"
            );
        }
    }

    // Change only the fixtures on disk while the gateway is stopped.
    restarted.0.kill().await.unwrap();
    assert_eq!(
        Connection::open(&limited_db)
            .unwrap()
            .execute("UPDATE metadata SET day = day - 1", [])
            .unwrap(),
        1
    );
    assert!(
        Connection::open(&ordinary_db)
            .unwrap()
            .execute("UPDATE history SET body = zeroblob(length(body))", [])
            .unwrap()
            > 0
    );

    let (_restarted, base) = start_gateway(root).await;
    // Startup maintenance must reset the expired grant before any new request.
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            let day = Connection::open_with_flags(&limited_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .and_then(|db| {
                    db.query_row("SELECT day FROM metadata", [], |row| row.get::<_, i32>(0))
                });
            if day.is_ok_and(|day| day == Utc::now().date_naive().num_days_from_ce()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("startup must roll over the UTC day while retaining the grant database");
    assert!(bodies(&limited_db).is_empty());
    delta_missed(resume(&base, "/mixin", limited_key).await.unwrap());
    delta_missed(resume(&base, "", ordinary_key).await.unwrap());
    // Replaying the identical baseline repairs a damaged ciphertext.
    completed(plain(&base, "", ordinary_key).await.unwrap(), &id).await;
    completed(resume(&base, "", ordinary_key).await.unwrap(), &next_id).await;

    let ordinary_bodies = bodies(&ordinary_db);
    for (grant, revoked) in [(&limited, &limited_db), (&ordinary, &ordinary_db)] {
        let id = grant["id"].as_str().unwrap();
        assert_eq!(keys(root, &["revoke", id]).await["revoked"], id);
        tokio::time::timeout(STARTUP_TIMEOUT, async {
            while revoked.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("revoking a key must remove its history database");
        if revoked == &limited_db {
            assert_eq!(bodies(&ordinary_db), ordinary_bodies);
            assert_eq!(
                plain(&base, "/mixin", limited_key).await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
            assert!(!revoked.exists());
        }
    }
    assert_eq!(inputs.lock().unwrap().len(), 10);
    upstream_task.abort();
}

#[tokio::test]
async fn lite_grant_continuations_restore_history_not_the_archived_tool_directory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = root.join("config.json");
    configure_provider(&config, listener.local_addr().unwrap());
    let mut stored = load_stored_config_from_path(&config).unwrap().unwrap();
    stored.providers[0].cached_models[0].supports_function_tools = Some(true);
    stored.providers[0].cached_models[0].supports_tool_search = Some(false);
    save_stored_config_to_path(&config, &stored).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let vendor=Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| {
        let id = {
            let mut seen = captured.lock().unwrap();
            seen.push(body);
            format!("resp_live_grant_{}", seen.len())
        };
        async move {
            let event = |typ: &str, status: &str| json!({"type":typ,"response":{"id":id,"object":"response","model":"sample","status":status,"output":[]}});
            let start=event("response.created","in_progress");
            let done=event("response.completed","completed");
            ([(header::CONTENT_TYPE,"text/event-stream")],format!("data: {start}\n\ndata: {done}\n\n"))
        }
    }));
    let upstream = tokio::spawn(async move { axum::serve(listener, vendor).await.unwrap() });
    let owner = keys(root, &["create", "--name", "live-tools"]).await;
    let key = owner["key"].as_str().unwrap();
    let (_gateway, base) = start_gateway(root).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    let tool = |n: &str| json!({"type":"function","name":n,"parameters":{"type":"object","properties":{"i":{"type":"integer"}}}});
    let inv = |n: &str| json!({"type":"additional_tools","role":"developer","tools":[tool(n)]});
    let msg = |s: &str| json!({"type":"message","role":"user","content":[{"type":"input_text","text":s}]});
    let meta = json!({"ws_request_header_x_openai_internal_codex_responses_lite":"true"});
    let harness = json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"fixture"}],
        "internal_chat_message_metadata_passthrough":{"content_item_kinds":["model.base_instructions"],
        "content_item_metadata":[{"provenance":{"type":"harness","hook":false}}]}});
    for (first_socket, next_socket) in [(false, true), (true, false)] {
        let session = format!("grant-tools-{first_socket}");
        let first = stream_turn(
            &client,
            &base,
            key,
            &session,
            first_socket,
            json!({"model":MODEL,"client_metadata":meta,"input":[inv("old"),harness,msg("first")]}),
        )
        .await;
        let id = &first["id"];
        let before = requests.lock().unwrap().len();
        let omitted = http_turn(
            &client,
            &base,
            key,
            &session,
            &json!({"model":MODEL,"previous_response_id":id,"input":[msg("next")]}),
        )
        .header("x-openai-internal-codex-responses-lite", "true")
        .send()
        .await
        .unwrap();
        assert_eq!(omitted.status(), StatusCode::BAD_REQUEST);
        assert!(
            omitted
                .text()
                .await
                .unwrap()
                .contains("current tool declarations")
        );
        assert_eq!(requests.lock().unwrap().len(), before);
        let mut follow = json!({"model":MODEL,"previous_response_id":id,"client_metadata":meta,"input":[inv("current"),msg("next")]});
        stream_turn(&client, &base, key, &session, next_socket, follow.clone()).await;
        {
            let seen = requests.lock().unwrap();
            let wire = seen.last().unwrap();
            assert_eq!(wire["tools"], json!([tool("current")]));
            let input = wire["input"].as_array().unwrap();
            assert!(input.contains(&msg("first")) && input.contains(&msg("next")));
            assert!(!input.iter().any(|i| i["type"] == "additional_tools"));
        }
        let mut amended = tool("current");
        amended["description"] = json!("updated schema");
        let revoked = json!({"type":"message","role":"developer",
            "content":[{"type":"input_text","text":"Removed tools:\n- withdrawn"}],
            "internal_chat_message_metadata_passthrough":{"content_item_kinds":["tools.removed_definition"]}});
        follow["input"] = json!([
            {"type":"additional_tools","role":"developer","tools":[tool("current"),tool("retained"),tool("withdrawn")]},
            harness, msg("before update"),
            {"type":"additional_tools","role":"developer","tools":[amended,tool("new")]},
            revoked, msg("after update")
        ]);
        stream_turn(&client, &base, key, &session, next_socket, follow.clone()).await;
        assert_eq!(
            requests.lock().unwrap().last().unwrap()["tools"],
            json!([amended, tool("retained"), tool("new")])
        );
        // A fresh connection must re-declare; the same connection may now
        // continue from its own accepted response and update that exact scope.
        let mut socket = connect_socket(&base, key, &session).await;
        let resumed = socket_events(&mut socket, follow.clone()).await;
        let completed = resumed.last().unwrap();
        assert_eq!(completed["type"], "response.completed");
        let delta = json!({"model":MODEL,"previous_response_id":completed["response"]["id"],
            "client_metadata":meta,"input":[inv("delta"),msg("same socket")]});
        let completed = socket_events(&mut socket, delta).await;
        assert_eq!(completed.last().unwrap()["type"], "response.completed");
        assert_eq!(
            requests.lock().unwrap().last().unwrap()["tools"],
            json!([amended, tool("retained"), tool("new"), tool("delta")])
        );
        follow["tools"] = json!([]);
        stream_turn(&client, &base, key, &session, next_socket, follow).await;
        assert_eq!(requests.lock().unwrap().last().unwrap()["tools"], json!([]));
        let non_lite = json!({"model":MODEL,"previous_response_id":id,"tools":[tool("new")],"input":[msg("normal protocol")]});
        stream_turn(&client, &base, key, &session, next_socket, non_lite).await;
        let seen = requests.lock().unwrap();
        assert_eq!(seen.last().unwrap()["tools"], json!([tool("new")]));
        assert!(
            !seen.last().unwrap()["input"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["type"] == "additional_tools")
        );
    }
    upstream.abort();
}
