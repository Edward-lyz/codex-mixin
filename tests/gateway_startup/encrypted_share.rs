//! Real CLI peers and a local binary WebSocket ferry. It can count frames
//! without seeing keys, model catalogs or the events inside the TLS stream.
use super::*;
use axum::body::{Body, Bytes};
use futures_util::{SinkExt, StreamExt};
use std::convert::Infallible;
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};
use tokio_util::task::AbortOnDropHandle;

async fn ferry(listener: TcpListener, frames: Arc<AtomicUsize>) {
    let mut control = accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap();
    control.send(Message::text("ready")).await.unwrap();
    loop {
        let stream = tokio::select! {
            msg = control.next() => {
                let Some(Ok(Message::Ping(_))) = msg else { return };
                // tungstenite queues the RFC 6455 Pong on read.
                control.flush().await.unwrap();
                continue;
            }
            socket = listener.accept() => socket.unwrap().0,
        };
        let mut client = accept_async(stream).await.unwrap();
        control
            .send(Message::text(uuid::Uuid::new_v4().to_string()))
            .await
            .unwrap();
        let mut host = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let count = frames.clone();
        tokio::spawn(async move {
            loop {
                let result = tokio::select! {
                    Some(Ok(msg)) = client.next() => host.send(msg).await,
                    Some(Ok(msg)) = host.next() => {
                        if msg.is_binary() { count.fetch_add(1, Ordering::Relaxed); }
                        client.send(msg).await
                    },
                    else => break,
                };
                if result.is_err() {
                    break;
                }
            }
        });
    }
}

#[tokio::test]
async fn live_catalog_and_batched_stream() {
    let host = tempfile::tempdir().unwrap();
    let client = tempfile::tempdir().unwrap();
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = relay.local_addr().unwrap().port();
    let frames = Arc::new(AtomicUsize::new(0));
    let _relay = AbortOnDropHandle::new(tokio::spawn(ferry(relay, frames.clone())));
    let release = Arc::new(Notify::new());
    let held = release.clone();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut provider = ProviderPreset::Custom.create("fixture", "local-only");
    provider.base_url = format!("http://{}", upstream.local_addr().unwrap());
    provider.model_source = ProviderModelSource::Static;
    provider.model_selection = ModelSelectionMode::All;
    provider.cached_models.push(ProviderModel {
        id: "first".into(),
        ..Default::default()
    });
    let mut stored = StoredGatewayConfig {
        providers: vec![provider],
        ..Default::default()
    };
    let path = host.path().join("config.json");
    save_stored_config_to_path(&path, &stored).unwrap();
    let app = Router::new().route("/v1/responses", post(move || {
        let held = held.clone();
        async move {
            let events = async_stream::stream! {
                yield Ok::<_, Infallible>(Bytes::from_static(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"fixture\"}}\n\n"));
                held.notified().await;
                for n in 0..100 {
                    let chunk=json!({"type":"response.output_text.delta","delta":format!("chunk-{n:03}")});
                    yield Ok(Bytes::from(format!("data: {chunk}\n\n")));
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                yield Ok(Bytes::from(quota_warmup_sse("first")));
            };
            ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(events))
        }
    }));
    let _upstream = AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(upstream, app).await.unwrap()
    }));
    let cmd = |dir: &std::path::Path| {
        let mut c = common::tokio_cli(dir);
        c.env("MIXIN_LOCAL_WORKER_PORT", port.to_string())
            .arg("--no-tui");
        c
    };
    let start = |dir: &std::path::Path| {
        common::Gateway(
            cmd(dir)
                .args(["start", "--bind", "127.0.0.1:0"])
                .kill_on_drop(true)
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        )
    };
    let mut publisher = start(host.path());
    wait_for_runtime(&host.path().join("runtime.json"), &mut publisher.0).await;
    let invite = cmd(host.path())
        .args([
            "remote",
            "share",
            "--via",
            "community",
            "--name",
            "test",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        invite.status.success(),
        "{}",
        String::from_utf8_lossy(&invite.stderr)
    );
    let issued: Value = serde_json::from_slice(&invite.stdout).unwrap();
    let join = cmd(client.path())
        .env("TEST_INVITE", issued["link"].as_str().unwrap())
        .args([
            "remote",
            "join",
            "--id",
            "source",
            "--link",
            "@env:TEST_INVITE",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        join.status.success(),
        "{}",
        String::from_utf8_lossy(&join.stderr)
    );
    let mut gateway = start(client.path());
    let runtime = wait_for_runtime(&client.path().join("runtime.json"), &mut gateway.0).await;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(STARTUP_TIMEOUT)
        .build()
        .unwrap();
    let url = format!("http://{}/v1", runtime.bind);
    let listed = cmd(client.path())
        .args(["provider", "list", "--json"])
        .output()
        .await
        .unwrap();
    assert!(listed.status.success());
    let list: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert!(
        list["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "source" && p["remote_relay"] == true)
    );
    let mut reply = http
        .post(format!("{url}/responses"))
        .json(&json!({"model":"first-fixture-source","input":"hello","stream":true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut body = Vec::new();
    while !String::from_utf8_lossy(&body).contains("response.created") {
        body.extend_from_slice(&reply.chunk().await.unwrap().unwrap());
    }
    // No completion, and no next token, until the client receives the first event.
    let before = frames.load(Ordering::Relaxed);
    release.notify_one();
    body.extend_from_slice(&reply.bytes().await.unwrap());
    let text = String::from_utf8(body).unwrap();
    let count = frames.load(Ordering::Relaxed) - before;
    eprintln!("100 tiny deltas and completion: {count} publisher WebSocket messages");
    assert!(
        count < 60,
        "expected batching, saw {count} encrypted messages"
    );
    let mut remaining = text.as_str();
    for n in 0..100 {
        remaining = remaining.split_once(&format!("chunk-{n:03}")).unwrap().1;
    }
    assert!(remaining.contains("response.completed"));
    // Live host changes must reach an idle receiver well before its former
    // five-minute check, without a manual refresh or another model invocation.
    stored.providers[0].cached_models.push(ProviderModel {
        id: "second".into(),
        ..Default::default()
    });
    save_stored_config_to_path(&path, &stored).unwrap();
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            let models: Value = http
                .get(format!("{url}/models"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if models["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == "second-fixture-source")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("encrypted invalidation did not refresh the receiver");
    let revoke = cmd(host.path())
        .args(["remote", "revoke", issued["id"].as_str().unwrap(), "--json"])
        .output()
        .await
        .unwrap();
    assert!(revoke.status.success());
    let denied = http
        .post(format!("{url}/responses"))
        .json(&json!({"model":"first-fixture-source","input":"again","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
}
