use super::*;
use std::hash::{Hash, Hasher};
use tokio::io::AsyncReadExt;
use tokio::sync::{Notify, mpsc};

#[derive(Clone)]
struct ControlledUpstream {
    requests: mpsc::UnboundedSender<Value>,
    events: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>>,
    disconnected: Arc<Notify>,
    connections: Arc<AtomicUsize>,
}

struct OfficialWsFixture {
    gateway: String,
    session: String,
    _auth: tempfile::TempDir,
    requests: mpsc::UnboundedReceiver<Value>,
    events: mpsc::UnboundedSender<Value>,
    disconnected: Arc<Notify>,
    connections: Arc<AtomicUsize>,
}

impl OfficialWsFixture {
    async fn start() -> Self {
        let (request_tx, requests) = mpsc::unbounded_channel();
        let (events, event_rx) = mpsc::unbounded_channel();
        let disconnected = Arc::new(Notify::new());
        let connections = Arc::new(AtomicUsize::new(0));
        let upstream = spawn_router(
            Router::new()
                .route(
                    "/v1/responses",
                    get(
                        |State(state): State<ControlledUpstream>, ws: WebSocketUpgrade| async move {
                            state.connections.fetch_add(1, Ordering::SeqCst);
                            ws.on_upgrade(move |socket| controlled_upstream(socket, state))
                        },
                    ),
                )
                .with_state(ControlledUpstream {
                    requests: request_tx,
                    events: Arc::new(tokio::sync::Mutex::new(event_rx)),
                    disconnected: disconnected.clone(),
                    connections: connections.clone(),
                }),
        )
        .await;
        let (gateway, auth) = spawn_official_lifecycle_gateway(upstream).await;
        Self {
            gateway,
            session: uuid::Uuid::new_v4().to_string(),
            _auth: auth,
            requests,
            events,
            disconnected,
            connections,
        }
    }

    async fn next_request(&mut self) -> Value {
        tokio::time::timeout(WS_RESPONSE_TIMEOUT, self.requests.recv())
            .await
            .expect("official upstream did not receive the request")
            .unwrap()
    }

    async fn assert_cancelled(&mut self) {
        tokio::time::timeout(WS_RESPONSE_TIMEOUT, self.disconnected.notified())
            .await
            .expect("client disconnect did not close the official upstream");
        assert_eq!(self.connections.load(Ordering::SeqCst), 1);
        assert!(
            self.requests.try_recv().is_err(),
            "unexpected upstream retry"
        );
    }
}

async fn controlled_upstream(mut socket: WebSocket, state: ControlledUpstream) {
    let _disconnect = NotifyOnDrop(state.disconnected.clone());
    let mut events = state.events.lock().await;
    loop {
        tokio::select! {
            message = socket.next() => match message {
                Some(Ok(AxumWsMessage::Text(text))) => {
                    state.requests.send(serde_json::from_str(&text).unwrap()).unwrap();
                }
                Some(Ok(AxumWsMessage::Binary(bytes))) => {
                    state.requests.send(serde_json::from_slice(&bytes).unwrap()).unwrap();
                }
                Some(Ok(AxumWsMessage::Ping(_) | AxumWsMessage::Pong(_))) => {}
                _ => break,
            },
            event = events.recv() => {
                let Some(event) = event else { break; };
                if socket.send(AxumWsMessage::Text(event.to_string().into())).await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn spawn_official_lifecycle_gateway(upstream: String) -> (String, tempfile::TempDir) {
    let mut config = test_config(upstream.clone());
    // The outer test deadline is much shorter than the upstream timeout: a
    // passing disconnect check cannot be explained by the gateway timing out.
    config.request_timeout = Duration::from_secs(60);
    config.official_responses_url = format!("{upstream}/v1/responses");
    let auth = tempfile::tempdir().unwrap();
    let auth_path = auth.path().join("auth.json");
    std::fs::write(
        &auth_path,
        r#"{"tokens":{"access_token":"codex-oauth-token","account_id":"account-1"}}"#,
    )
    .unwrap();
    config.codex_auth_path = auth_path.clone();
    configure_default_official_fixture(&mut config, auth_path);
    (spawn_gateway_with_config(config).await, auth)
}

fn lifecycle_client_request(
    gateway: &str,
    session: &str,
) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let mut request = format!("{}/v1/responses", gateway.replacen("http://", "ws://", 1))
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer gateway-key".parse().unwrap());
    request
        .headers_mut()
        .insert("session-id", session.parse().unwrap());
    request
}

fn official_turn(previous: Option<&str>) -> Value {
    let mut body = responses_request();
    body["model"] = json!("gpt-5.5");
    body["type"] = json!("response.create");
    if let Some(previous) = previous {
        body["previous_response_id"] = json!(previous);
        body["input"] = json!([{
            "type":"message", "role":"user",
            "content":[{"type":"input_text", "text":format!("continue after {previous}")}]
        }]);
    }
    body
}

fn official_event(event_type: &str, id: &str) -> Value {
    json!({
        "type": event_type,
        "response": {
            "id": id, "model": "gpt-5.5",
            "usage": {"input_tokens": 10000, "input_tokens_details": {"cached_tokens": 8000}, "output_tokens": 3},
            "output": []
        }
    })
}

async fn wait_for_usage(gateway: &str, session: &str, count: usize) -> Vec<Value> {
    // The usage ledger is shared by parallel gateway fixtures. Select only
    // this synthetic conversation using the displayed session hash.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    session.hash(&mut hasher);
    let session_tag = format!("{:08x}", hasher.finish() as u32);
    let client = reqwest::Client::new();
    tokio::time::timeout(WS_RESPONSE_TIMEOUT, async {
        loop {
            let turns = client
                .get(format!(
                    "{gateway}/v1/usage/turns?provider=openai&limit=5000"
                ))
                .bearer_auth("gateway-key")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Vec<Value>>()
                .await
                .unwrap();
            let turns: Vec<_> = turns
                .into_iter()
                .filter(|turn| turn["session"] == session_tag)
                .collect();
            if turns.len() >= count {
                return turns;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("official usage turn was not recorded")
}

fn assert_observed_usage(turn: &Value) {
    assert_eq!(turn["input_tokens"], 2000);
    assert_eq!(turn["cache_read_tokens"], 8000);
    assert_eq!(turn["output_tokens"], 3);
}

#[tokio::test]
async fn official_http_usage_then_done_keeps_the_passthrough_turn_completed() {
    let event = json!({"type":"response.in_progress","response":{"id":"resp_official","usage":{"input_tokens":11}}});
    let wire = format!("data: {event}\n\ndata: [DONE]\n\n");
    let sent = wire.clone();
    let upstream = Router::new().route(
        "/v1/responses",
        post(move |_body: bytes::Bytes| {
            let sent = sent.clone();
            async move { ([(header::CONTENT_TYPE, "text/event-stream")], sent) }
        }),
    );
    let (gateway, _auth) = spawn_official_lifecycle_gateway(spawn_router(upstream).await).await;
    let session = uuid::Uuid::new_v4().to_string();
    let mut body = responses_request();
    body["model"] = json!("gpt-5.5");
    let text = reqwest::Client::new()
        .post(format!("{gateway}/v1/responses"))
        .bearer_auth("gateway-key")
        .header("session-id", &session)
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(text, wire);
    let turns = wait_for_usage(&gateway, &session, 1).await;
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["status"], "completed", "{turns:?}");
    assert_eq!(turns[0]["input_tokens"], 11);
}

#[tokio::test]
async fn official_websocket_disconnect_during_handshake_cancels_transport() {
    for graceful in [true, false] {
        assert_handshake_cancelled(graceful).await;
    }
}

async fn assert_handshake_cancelled(graceful: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let started = Arc::new(Notify::new());
    let disconnected = Arc::new(Notify::new());
    let session = uuid::Uuid::new_v4().to_string();
    tokio::spawn({
        let started = started.clone();
        let disconnected = disconnected.clone();
        let expected = session.clone();
        async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let mut buf = [0; 1024];
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                received.extend_from_slice(&buf[..n]);
                if received.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            // Deliberately never send the 101 upgrade response.
            assert!(
                String::from_utf8(received)
                    .unwrap()
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case(&format!("session-id: {expected}")))
            );
            started.notify_one();
            match socket.read(&mut buf).await {
                Ok(0) => {}
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                other => panic!("expected the pending handshake to be closed: {other:?}"),
            }
            disconnected.notify_one();
        }
    });
    let (gateway, _auth) = spawn_official_lifecycle_gateway(upstream).await;
    let mut request = lifecycle_client_request(&gateway, &session);
    if !graceful {
        let value = request.headers_mut().remove("session-id").unwrap();
        request.headers_mut().insert("session_id", value);
    }
    let (mut client, _) = connect_async(request).await.unwrap();
    client
        .send(WsMessage::Text(official_turn(None).to_string().into()))
        .await
        .unwrap();
    tokio::time::timeout(WS_RESPONSE_TIMEOUT, started.notified())
        .await
        .unwrap();
    let _closing = if graceful {
        client.send(WsMessage::Close(None)).await.unwrap();
        Some(client)
    } else {
        drop(client);
        None
    };
    tokio::time::timeout(WS_RESPONSE_TIMEOUT, disconnected.notified())
        .await
        .expect("the upstream handshake survived client close");
    let turns = wait_for_usage(&gateway, &session, 1).await;
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["status"], "failed");
}

#[tokio::test]
async fn official_websocket_disconnect_cancels_wait_and_preserves_known_usage() {
    for (graceful, partial_usage) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut fixture = OfficialWsFixture::start().await;
        let (mut client, _) =
            connect_async(lifecycle_client_request(&fixture.gateway, &fixture.session))
                .await
                .unwrap();
        client
            .send(WsMessage::Text(official_turn(None).to_string().into()))
            .await
            .unwrap();
        fixture.next_request().await;
        if partial_usage {
            fixture
                .events
                .send(official_event("response.created", "partial"))
                .unwrap();
            let progress = tokio::time::timeout(WS_RESPONSE_TIMEOUT, client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(progress.to_text().unwrap().contains("response.created"));
        }
        // Keep a graceful-closing socket in scope, so this tests the Close
        // frame itself (as distinct from dropping the TCP connection).
        let _closing = if graceful {
            client.send(WsMessage::Close(None)).await.unwrap();
            Some(client)
        } else {
            drop(client);
            None
        };
        fixture.assert_cancelled().await;
        let turns = wait_for_usage(&fixture.gateway, &fixture.session, 1).await;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0]["status"], "failed");
        if partial_usage {
            assert_observed_usage(&turns[0]);
        } else {
            assert!(turns[0]["input_tokens"].is_null());
            assert!(turns[0]["cache_read_tokens"].is_null());
            assert!(turns[0]["output_tokens"].is_null());
        }
    }
}

#[tokio::test]
async fn official_websocket_terminal_blocked_on_client_write_is_not_completed() {
    let mut fixture = OfficialWsFixture::start().await;
    let request = lifecycle_client_request(&fixture.gateway, &fixture.session);
    let addr = fixture
        .gateway
        .trim_start_matches("http://")
        .parse()
        .unwrap();
    let tcp = tokio::net::TcpSocket::new_v4().unwrap();
    tcp.set_recv_buffer_size(4096).unwrap();
    let (mut client, _) =
        tokio_tungstenite::client_async(request, tcp.connect(addr).await.unwrap())
            .await
            .unwrap();
    client
        .send(WsMessage::Text(official_turn(None).to_string().into()))
        .await
        .unwrap();
    fixture.next_request().await;
    let mut completed = official_event("response.completed", "large-terminal");
    // Fill the downstream TCP window instead of relying on a race between
    // Close and a small terminal frame. Its counters have already been parsed
    // when the first bytes of the frame reach the client.
    completed["response"]["output"] = json!([{
        "type":"message", "role":"assistant", "content":[
            {"type":"output_text","text":"x".repeat(8 * 1024 * 1024)}
        ]
    }]);
    fixture.events.send(completed).unwrap();
    let mut first_bytes = [0; 2];
    tokio::time::timeout(
        WS_RESPONSE_TIMEOUT,
        client.get_mut().read_exact(&mut first_bytes),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        first_bytes[0] & 0x0f,
        0x01,
        "expected a terminal text frame"
    );
    drop(client);
    fixture.assert_cancelled().await;
    let turns = wait_for_usage(&fixture.gateway, &fixture.session, 1).await;
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["status"], "failed");
    assert_observed_usage(&turns[0]);
}

#[tokio::test]
async fn official_websocket_reconnects_when_the_quota_credential_changes() {
    let (url, requests, auth, _, connections, _) =
        spawn_mock_official(OfficialWebSocketBehavior::Persistent).await;
    let (gateway, home) = spawn_official_lifecycle_gateway(url).await;
    let (mut client, _) = connect_async(lifecycle_client_request(&gateway, "rotating-login"))
        .await
        .unwrap();
    let mut previous = None;
    for token in ["codex-oauth-token", "replacement-oauth-token"] {
        std::fs::write(
            home.path().join("auth.json"),
            json!({
                "tokens":{"access_token":token,"account_id":"account-1"}
            })
            .to_string(),
        )
        .unwrap();
        client
            .send(WsMessage::Text(
                official_turn(previous.as_deref()).to_string().into(),
            ))
            .await
            .unwrap();
        let frames =
            tokio::time::timeout(WS_RESPONSE_TIMEOUT, websocket_response_frames(&mut client))
                .await
                .unwrap();
        let completed: Value = serde_json::from_str(frames.last().unwrap()).unwrap();
        assert_eq!(completed["type"], "response.completed", "{completed}");
        previous = Some(completed["response"]["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    assert_eq!(
        auth.lock().unwrap()[1].as_deref(),
        Some("Bearer replacement-oauth-token")
    );
    // A new connection needs replayed history, not the old socket's ID.
    let received = requests.lock().unwrap();
    assert!(received[1]["previous_response_id"].is_null());
    assert!(received[1]["input"].as_array().unwrap().len() > 1);
}

#[tokio::test]
async fn official_websocket_pipelined_turns_preserve_history_and_connection() {
    let mut fixture = OfficialWsFixture::start().await;
    let (mut client, _) =
        connect_async(lifecycle_client_request(&fixture.gateway, &fixture.session))
            .await
            .unwrap();
    client
        .send(WsMessage::Text(official_turn(None).to_string().into()))
        .await
        .unwrap();
    fixture.next_request().await;
    // Queue both text and binary requests while the first turn is still in
    // flight, including a control frame between them.
    let second = official_turn(Some("first"));
    let third = official_turn(Some("second"));
    client
        .send(WsMessage::Text(second.to_string().into()))
        .await
        .unwrap();
    client.send(WsMessage::Ping(vec![9].into())).await.unwrap();
    client
        .send(WsMessage::Binary(
            serde_json::to_vec(&third).unwrap().into(),
        ))
        .await
        .unwrap();

    for (id, next) in [
        ("first", Some(&second)),
        ("second", Some(&third)),
        ("third", None),
    ] {
        fixture
            .events
            .send(official_event("response.completed", id))
            .unwrap();
        let frames =
            tokio::time::timeout(WS_RESPONSE_TIMEOUT, websocket_response_frames(&mut client))
                .await
                .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(frames.last().unwrap()).unwrap()["response"]["id"],
            id
        );
        if let Some(next) = next {
            let received = fixture.next_request().await;
            assert_eq!(
                received["previous_response_id"],
                next["previous_response_id"]
            );
            assert_eq!(received["input"], next["input"]);
        }
    }
    let turns = wait_for_usage(&fixture.gateway, &fixture.session, 3).await;
    assert_eq!(turns.len(), 3);
    for turn in turns {
        assert_eq!(turn["status"], "completed");
        assert_observed_usage(&turn);
    }
    // The fixture is access-only. Preserve an unrecoverable first-frame
    // rejection and never replay an already started response.
    for started in [true, false] {
        client
            .send(WsMessage::Text(official_turn(None).to_string().into()))
            .await
            .unwrap();
        fixture.next_request().await;
        if started {
            fixture
                .events
                .send(official_event("response.created", "started"))
                .unwrap();
        }
        fixture
            .events
            .send(json!({
                "type":"error", "status":401, "error":{"code":"token_expired","message":"expired"}
            }))
            .unwrap();
        let frames =
            tokio::time::timeout(WS_RESPONSE_TIMEOUT, websocket_response_frames(&mut client))
                .await
                .unwrap();
        assert_eq!(frames.len(), if started { 2 } else { 1 });
        let failure: Value = serde_json::from_str(frames.last().unwrap()).unwrap();
        assert_eq!(failure["type"], "response.failed");
        assert_eq!(failure["response"]["error"]["code"], "token_expired");
        if started {
            fixture.assert_cancelled().await;
        } else {
            assert_eq!(fixture.connections.load(Ordering::SeqCst), 2);
            assert!(fixture.requests.try_recv().is_err());
        }
    }
    client.send(WsMessage::Close(None)).await.unwrap();
    tokio::time::timeout(WS_RESPONSE_TIMEOUT, fixture.disconnected.notified())
        .await
        .unwrap();
}
