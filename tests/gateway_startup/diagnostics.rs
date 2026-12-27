use super::*;
use axum::Json;
use codex_mixin::config::FailoverRoute;
use codex_mixin::provider::ProviderProtocol::{AnthropicMessages, OpenAiChat, OpenAiResponses};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// A relay can echo private request data in any error field, including its code.
const PRIVATE_MARKER: &str = "private-fixture-marker";

async fn chat_rejection(Json(body): Json<Value>) -> Response {
    let code = match body["model"].as_str().unwrap() {
        "echo" => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                "All personal Antigravity workers are busy",
            )
                .into_response();
        }
        "shared" => "insufficient_quota",
        "burst" => "rate_limit_exceeded",
        _ => PRIVATE_MARKER,
    };
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({"error":{
            "code":code,
            "message":format!("{PRIVATE_MARKER} insufficient_quota")
        }})),
    )
        .into_response()
}

async fn start_fixture(
    root: &std::path::Path,
    offline_address: std::net::SocketAddr,
) -> (common::Gateway, String) {
    let app = Router::new()
        .route("/chat", post(chat_rejection))
        .route(
            "/failed-stream",
            post(|| async {
                let event = json!({
                    "type":"response.failed",
                    "response":{"status":"failed","error":{"message":PRIVATE_MARKER}}
                });
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!("event: response.failed\ndata: {event}\n\n"),
                )
            }),
        )
        .route(
            "/backup",
            post(|| async { quota_warmup_http_response("shared") }),
        )
        .route(
            "/messages",
            post(|| async { (StatusCode::UNAUTHORIZED, PRIVATE_MARKER) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let provider = |id: &str, protocol, path: &str, models: &[&str]| {
        let mut provider = ProviderPreset::Custom.create(id, "private-provider-fixture");
        provider.base_url = base_url.clone();
        provider.protocol = protocol;
        provider.api_path = path.into();
        provider.model_source = ProviderModelSource::Static;
        provider.selected_models = models.iter().map(|id| (*id).to_owned()).collect();
        provider.cached_models = models
            .iter()
            .map(|id| ProviderModel {
                id: (*id).to_owned(),
                ..Default::default()
            })
            .collect();
        provider
    };
    let mut offline = provider("offline", OpenAiChat, "/chat", &["shared"]);
    offline.base_url = format!("https://{offline_address}");
    save_stored_config_to_path(
        &root.join("config.json"),
        &StoredGatewayConfig {
            providers: vec![
                provider(
                    "alpha",
                    OpenAiChat,
                    "/chat",
                    &["shared", "burst", "unknown", "echo"],
                ),
                provider("beta", OpenAiResponses, "/backup", &["shared"]),
                provider("gamma", OpenAiResponses, "/failed-stream", &["failed"]),
                provider("native", AnthropicMessages, "/messages", &["shared"]),
                offline,
            ],
            failover_routes: vec![
                FailoverRoute {
                    id: Some("desk".into()),
                    source: "shared-alpha".into(),
                    fallbacks: vec!["shared-beta".into()],
                },
                FailoverRoute {
                    id: Some("recover".into()),
                    source: "failed-gamma".into(),
                    fallbacks: vec!["shared-beta".into()],
                },
            ],
            gateway_api_key: Some("private-client-fixture".into()),
            official_selected_models: Some(Vec::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut gateway = common::Gateway(
        common::tokio_cli(root)
            .args(["--no-tui", "start", "--bind", "127.0.0.1:0", "--log-file"])
            .arg(root.join("gateway.log"))
            .env_remove("RUST_LOG")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let address = wait_for_runtime(&root.join("runtime.json"), &mut gateway.0)
        .await
        .bind;
    (gateway, address)
}

#[tokio::test]
async fn failed_attempt_logs_the_resolved_target_and_safe_next_step_even_after_failover() {
    let directory = tempfile::tempdir().unwrap();
    // A bound but non-listening socket may refuse a connection or time out
    // depending on the OS. Keep the loopback port occupied by a listener and
    // reject its TLS handshake with a plain HTTP reply instead. That produces
    // a non-timeout connection error, without a certificate trust decision.
    let offline_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let offline_address = offline_listener.local_addr().unwrap();
    let rejected_handshake = tokio::spawn(async move {
        let (mut peer, _) = offline_listener.accept().await.unwrap();
        let mut record_header = [0; 5];
        peer.read_exact(&mut record_header).await.unwrap();
        assert_eq!(record_header[0], 22, "expected a TLS handshake record");
        let length = usize::from(u16::from_be_bytes([record_header[3], record_header[4]]));
        let mut record = vec![0; length];
        peer.read_exact(&mut record).await.unwrap();
        assert_eq!(record.first(), Some(&1), "expected a ClientHello");
        peer.write_all(
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        peer.shutdown().await.unwrap();
    });
    let (_gateway, address) = start_fixture(directory.path(), offline_address).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let request = |path: &str| {
        client
            .post(format!("http://{address}/v1/{path}"))
            .bearer_auth("private-client-fixture")
    };
    let responses = |model: &str| {
        request("responses")
            .json(&json!({"model":model,"stream":true,"input":"private-input-fixture"}))
    };
    let answer = responses("auto/desk")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let body = answer.text().await.unwrap();
    assert!(
        body.contains("response.completed") && body.contains("shared-beta"),
        "{body}"
    );
    assert!(!body.contains(PRIVATE_MARKER));
    for model in ["burst-alpha", "unknown-alpha"] {
        let rejected = responses(model).send().await.unwrap();
        assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            rejected.json::<Value>().await.unwrap()["error"]["message"],
            format!("{PRIVATE_MARKER} insufficient_quota")
        );
    }
    // A remote 429 may echo the local worker message verbatim.
    let echo = responses("echo-alpha").send().await.unwrap();
    assert_eq!(echo.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        echo.text().await.unwrap(),
        "All personal Antigravity workers are busy"
    );
    // A stream failure carries untrusted text in GatewayError::Upstream.
    // Exercise both the final HTTP error and the recovered failover log.
    let rejected = request("responses")
        .json(&json!({"model":"failed-gamma","stream":false,"input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_GATEWAY);
    let recovered = responses("auto/recover")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        recovered.contains("shared-beta") && recovered.contains("response.completed"),
        "{recovered}"
    );
    let native = request("messages")
        .json(&json!({
            "model":"shared-native",
            "max_tokens":64,
            "messages":[{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(native.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(native.text().await.unwrap(), PRIVATE_MARKER);
    let offline = tokio::time::timeout(STARTUP_TIMEOUT, responses("shared-offline").send())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(STARTUP_TIMEOUT, rejected_handshake)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(offline.status(), StatusCode::BAD_GATEWAY);
    assert!(
        !offline
            .text()
            .await
            .unwrap()
            .contains(&offline_address.to_string())
    );
    let local = responses("missing-fixture-model").send().await.unwrap();
    assert_eq!(local.status(), StatusCode::BAD_REQUEST);

    let text = fs::read_to_string(directory.path().join("gateway.log")).unwrap();
    for marker in [
        PRIVATE_MARKER,
        "private-provider-fixture",
        "private-client-fixture",
        "private-input-fixture",
    ] {
        assert!(!text.contains(marker), "private fixture in gateway log");
    }
    assert!(
        !text.contains("upstream_tls_certificate_untrusted"),
        "{text}"
    );
    assert_attempts(&text);
}

fn assert_attempts(text: &str) {
    for event in ["model failover", "gateway upstream request failed"] {
        assert!(
            text.lines()
                .any(|line| line.contains(event) && line.contains("error_kind=\"upstream_error\"")),
            "{event}"
        );
    }
    let failures = text
        .lines()
        .filter(|line| line.contains("provider_attempt_failed"))
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), 6, "{failures:#?}");
    assert!(
        failures.iter().any(|line| {
            line.contains("provider_id=\"offline\"")
                && line.contains("upstream_model_id=\"shared\"")
                && line.contains("error_kind=\"connection\"")
                && line.contains("next_step=\"check_endpoint_and_proxy\"")
                && !line.contains("http_status=")
        }),
        "{failures:#?}"
    );
    let expect_http = |provider: &str, model: &str, status: u16, kind: &str, action: &str| {
        assert!(
            failures.iter().any(|line| {
                line.contains(&format!("provider_id=\"{provider}\""))
                    && line.contains(&format!("upstream_model_id=\"{model}\""))
                    && line.contains(&format!("catalog_slug=\"{model}-{provider}\""))
                    && line.contains(&format!("http_status={status}"))
                    && line.contains(&format!("error_kind=\"{kind}\""))
                    && line.contains(&format!("next_step=\"{action}\""))
            }),
            "missing diagnostic for {model}-{provider}: {failures:#?}"
        );
    };
    expect_http(
        "alpha",
        "shared",
        429,
        "quota_exhausted",
        "check_provider_quota",
    );
    expect_http("alpha", "burst", 429, "rate_limited", "retry_later");
    expect_http(
        "alpha",
        "echo",
        429,
        "limit_reached",
        "check_provider_limits",
    );
    expect_http(
        "alpha",
        "unknown",
        429,
        "limit_reached",
        "check_provider_limits",
    );
    expect_http(
        "native",
        "shared",
        401,
        "authentication",
        "check_provider_credentials",
    );
}
