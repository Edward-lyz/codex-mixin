//! Real CLI peers and a local binary WebSocket ferry. It can count frames
//! without seeing keys, model catalogs or the events inside the TLS stream.
use super::*;
use axum::body::{Body, Bytes};
use bytes::{Buf, BufMut, BytesMut};
use futures_util::{SinkExt, StreamExt};
use std::{collections::HashMap, convert::Infallible};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{Message, handshake::server},
};
use tokio_util::task::AbortOnDropHandle;

// Match v2 wire limits independently of the production parser.
const FRAME: usize = 1 << 20;
const MAX_RECORDS: usize = 64;
#[derive(Default)]
struct Traffic {
    host: AtomicUsize,
    clients: AtomicUsize,
    peak: AtomicUsize,
    uploads: Mutex<Vec<usize>>,
}

struct Endpoint<'a>(&'a str);

impl server::Callback for Endpoint<'_> {
    fn on_request(
        self,
        request: &server::Request,
        response: server::Response,
    ) -> Result<server::Response, server::ErrorResponse> {
        let role = self.0;
        assert!(
            request
                .uri()
                .path()
                .starts_with(&format!("/_mixin/v2/{role}/"))
        );
        Ok(response)
    }
}

async fn upgrade(stream: TcpStream, role: &str) -> WebSocketStream<TcpStream> {
    accept_hdr_async(stream, Endpoint(role)).await.unwrap()
}

fn packet(op: u8, id: u16, bytes: &[u8]) -> Message {
    let mut frame = BytesMut::new();
    frame.put_u8(op);
    frame.put_u16(id);
    frame.extend_from_slice(bytes);
    Message::Binary(frame.freeze())
}

fn unpack(mut bytes: Bytes) -> Vec<(u16, Option<Bytes>)> {
    assert!(bytes.len() <= FRAME);
    match bytes.get_u8() {
        0x00 => {
            let id = bytes.get_u16();
            assert!(!bytes.is_empty());
            vec![(id, Some(bytes))]
        }
        0x02 => {
            let id = bytes.get_u16();
            assert!(bytes.is_empty());
            vec![(id, None)]
        }
        0x10 => {
            let mut records = Vec::new();
            while !bytes.is_empty() {
                let id = bytes.get_u16();
                let len = bytes.get_u32();
                assert_ne!(len, 0);
                records.push((id, (len != u32::MAX).then(|| bytes.split_to(len as usize))));
            }
            assert!((1..=MAX_RECORDS).contains(&records.len()));
            records
        }
        op => panic!("unexpected mux opcode {op}"),
    }
}

type Peer = futures_util::stream::SplitSink<WebSocketStream<TcpStream>, Message>;

async fn downlink(msg: Message, peers: &mut HashMap<u16, Peer>, traffic: &Traffic) {
    let Message::Binary(bytes) = msg else {
        panic!("expected binary host frame")
    };
    traffic.host.fetch_add(1, Ordering::Relaxed);
    for (id, data) in unpack(bytes) {
        if let Some(data) = data {
            if let Some(peer) = peers.get_mut(&id) {
                let _ = peer.send(Message::Binary(data)).await;
            }
        } else {
            peers.remove(&id);
        }
    }
}

async fn ferry(listener: TcpListener, traffic: Arc<Traffic>) {
    let mut control = upgrade(listener.accept().await.unwrap().0, "host").await;
    // READY with epoch one, followed by compact u16 slot identifiers.
    control
        .send(Message::Binary(Bytes::from_static(&[3, 0, 0, 0, 1])))
        .await
        .unwrap();
    let mut peers = HashMap::new();
    let mut readers = tokio::task::JoinSet::new();
    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let mut id = 0u16;
    loop {
        tokio::select! {
            msg=control.next()=>match msg {
                Some(Ok(Message::Ping(_)))=>control.flush().await.unwrap(),
                Some(Ok(msg))=>downlink(msg,&mut peers,&traffic).await,
                _=>return,
            },
            Some(packet)=rx.recv()=>control.send(packet).await.unwrap(),
            Some(result)=readers.join_next()=>{
                let closed=result.unwrap();
                if peers.remove(&closed).is_some() {control.send(packet(2,closed,&[])).await.unwrap();}
            }
            socket=listener.accept()=>{
                let (writer,mut reader)=upgrade(socket.unwrap().0,"client").await.split();
                id+=1;
                peers.insert(id,writer);
                traffic.clients.fetch_add(1,Ordering::Relaxed);
                traffic.peak.fetch_max(peers.len(),Ordering::Relaxed);
                control.send(packet(1,id,&[])).await.unwrap();
                let tx=tx.clone();
                let traffic=traffic.clone();
                readers.spawn(async move {
                    let mut first=true;
                    while let Some(Ok(Message::Binary(bytes)))=reader.next().await {
                        assert!((1..=FRAME).contains(&bytes.len()));
                        if first {
                            // TLS Handshake record, with no out-of-band DER.
                            assert_eq!(bytes[0],0x16);
                            first=false;
                        }
                        traffic.uploads.lock().unwrap().push(bytes.len());
                        tx.send(packet(0,id,&bytes)).await.unwrap();
                    }
                    id
                });
            }
        }
    }
}

fn verify_events(text: &str) {
    let mut visible = String::new();
    let mut arguments = String::new();
    let mut custom = [String::new(), String::new()];
    let mut custom_chunks = 0;
    let mut tools = 0;
    let mut sequence = 0;
    let mut annotated = 0;
    for value in text
        .lines()
        .filter_map(|s| serde_json::from_str::<Value>(s.strip_prefix("data:")?).ok())
    {
        if let Some(number) = value["sequence_number"].as_u64() {
            assert_eq!(number, sequence);
            sequence += 1;
        }
        match value["type"].as_str() {
            Some("response.output_text.delta") => {
                assert!(value["sequence_number"].is_u64());
                if !value["logprobs"].is_null() {
                    assert_eq!(value["delta"], "chunk-050");
                    assert_eq!(
                        value["logprobs"],
                        json!([{"token":"chunk-050","logprob":-0.5}])
                    );
                    assert_eq!(value["citations"], json!([{"id":"source"}]));
                    annotated += 1;
                }
                visible.push_str(value["delta"].as_str().unwrap())
            }
            Some("response.function_call_arguments.delta") => {
                assert!(value["sequence_number"].is_u64());
                arguments.push_str(value["delta"].as_str().unwrap());
                tools += 1;
            }
            Some("response.custom_tool_call_input.delta") => {
                let slot = value["output_index"].as_u64().unwrap() as usize - 2;
                assert_eq!(value["item_id"], format!("custom-{slot}"));
                custom[slot].push_str(value["delta"].as_str().unwrap());
                custom_chunks += 1;
            }
            Some("response.completed") => assert!(value["sequence_number"].is_u64()),
            _ => (),
        }
    }
    assert_eq!(
        visible,
        (0..100)
            .map(|n| format!("chunk-{n:03}"))
            .collect::<String>()
    );
    assert_eq!(
        arguments,
        (0..50).map(|n| format!("arg-{n:03}")).collect::<String>()
    );
    assert_eq!(annotated, 1);
    assert!(tools < 5);
    for (slot, text) in custom.iter().enumerate() {
        assert_eq!(
            *text,
            (0..32)
                .map(|i| format!("input-{slot}-{i}\n"))
                .collect::<String>()
        );
    }
    assert!(
        custom_chunks < 6,
        "unbatched custom tool input: {custom_chunks}"
    );
    assert!(text.contains("response.completed"));
    assert!(!text.contains("mixin.route"));
}

async fn history_turns(http: &reqwest::Client, url: &str, traffic: &Traffic, resumed: bool) {
    // 50,000 fixed-width 24-byte records make ~1.14 MiB. Use the high
    // 24 bits of a Fibonacci hash for varied, reproducible hex IDs.
    // Plain zstd must still carry the IDs, even with the repeated label.
    let mut records = (0..52_500u32).map(|n| {
        let id = n.wrapping_mul(0x9e37_79b9) >> 8;
        format!("message number {id:08x}\n")
    });
    let history = records.by_ref().take(50_000).collect::<String>();
    // Keep the first 95% verbatim and replace the last 2,500 records.
    let mut followup = history[..history.len() * 95 / 100].to_owned();
    followup.extend(records);
    // An unrelated request on the same paired connection must neither use
    // the other thread's dictionary nor evict it before the follow-up.
    let unrelated = history.replace("message number", "another record");
    let unrelated = format!("message number 00000000\n{unrelated}");
    let mut totals = Vec::new();
    for (thread, input, max) in [
        ("first", history, 2),
        ("second", unrelated, 2),
        ("first", followup, 1),
    ] {
        traffic.uploads.lock().unwrap().clear();
        let response = http
            .post(format!("{url}/responses"))
            .header("thread-id", thread)
            .json(&json!({"model":"first-fixture-source","input":input,"stream":true}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(response.contains("response.completed"));
        let sizes = traffic.uploads.lock().unwrap();
        // Ignore TLS-wrapped H2 acknowledgements and window updates. The
        // deliberately varied new tail alone exceeds one 512-byte block.
        let frames = sizes.iter().filter(|&&bytes| bytes > 512).count();
        assert!(
            frames <= max && (resumed || frames > 0),
            "upload sizes {sizes:?}"
        );
        totals.push(sizes.iter().sum::<usize>());
    }
    if resumed {
        // After a route switch even an unchanged request can reference the
        // authenticated host's previous base without resending its history.
        assert!(totals.iter().all(|&n| n < 25 * 1024), "resumed: {totals:?}");
        return;
    }
    // Plain compression must be observably larger than a warm dictionary.
    assert!(
        totals[..2]
            .iter()
            .all(|&size| size > 100 * 1024 && size < FRAME),
        "upload bytes {totals:?}"
    );
    assert!(
        totals[2] < 25 * 1024 && totals[2] * 4 < totals[0],
        "upload bytes {totals:?}"
    );
}
#[tokio::test]
async fn live_catalog_and_batched_stream() {
    let host = tempfile::tempdir().unwrap();
    let client = tempfile::tempdir().unwrap();
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = relay.local_addr().unwrap().port();
    let frames = Arc::new(Traffic::default());
    let primary = AbortOnDropHandle::new(tokio::spawn(ferry(relay, frames.clone())));
    let backup = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backup_port = backup.local_addr().unwrap().port();
    let backup_frames = Arc::new(Traffic::default());
    let _backup = AbortOnDropHandle::new(tokio::spawn(ferry(backup, backup_frames.clone())));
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
    let app = Router::new().route("/v1/responses", post(move |body:Bytes| {
        let held = held.clone();
        async move {
            let events = async_stream::stream! {
                yield Ok::<_, Infallible>(Bytes::from_static(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"fixture\"}}\n\n"));
                if body.len()>FRAME {
                    assert!(memchr::memmem::find(&body,b"message number 00000000").is_some());
                    yield Ok(Bytes::from(quota_warmup_sse("first")));
                    return;
                }
                held.notified().await;
                for n in 0..100 {
                    let mut chunk=json!({"type":"response.output_text.delta","sequence_number":n,"delta":format!("chunk-{n:03}")});
                    // Place one metadata barrier halfway through a visible burst.
                    if n==50 {
                        chunk["logprobs"]=json!([{"token":"chunk-050","logprob":-0.5}]);
                        chunk["citations"]=json!([{"id":"source"}]);
                    }
                    yield Ok(Bytes::from(format!("data: {chunk}\n\n")));
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                for n in 0..50 {
                    let chunk=json!({"type":"response.function_call_arguments.delta","sequence_number":100+n,"item_id":"call","output_index":1,"delta":format!("arg-{n:03}")});
                    yield Ok(Bytes::from(format!("data: {chunk}\n\n")));
                }
                // Two adjacent custom calls must remain separate even when batched.
                let mut sequence = 150;
                for slot in 0..2 {
                    for i in 0..32 {
                        let chunk=json!({"type":"response.custom_tool_call_input.delta","sequence_number":sequence,"item_id":format!("custom-{slot}"),"output_index":2+slot,"delta":format!("input-{slot}-{i}\n")});
                        yield Ok(Bytes::from(format!("data: {chunk}\n\n")));
                        sequence += 1;
                    }
                }
                let end=quota_warmup_sse("first").replacen("data: {",&format!("data: {{\"sequence_number\":{sequence},"),1);
                yield Ok(Bytes::from(end));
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
            .env("MIXIN_LOCAL_BACKUP_PORT", backup_port.to_string())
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
    let validity_minutes = 5;
    let issued_after = chrono::Utc::now().timestamp();
    let invite = cmd(host.path())
        .args([
            "remote",
            "share",
            "--via",
            "community",
            "--name",
            "test",
            "--expires-in-minutes",
            &validity_minutes.to_string(),
            "--max-devices",
            "1",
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
    let issued_before = chrono::Utc::now().timestamp();
    let validity_seconds = validity_minutes * 60;
    assert!(
        ((issued_after + validity_seconds)..=(issued_before + validity_seconds))
            .contains(&issued["expires_at"].as_i64().unwrap())
    );
    assert_eq!(issued["max_devices"], 1);
    assert_eq!(issued["remaining_devices"], 1);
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
    let paired = frames.clients.load(Ordering::Relaxed);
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
    assert_eq!(
        frames.clients.load(Ordering::Relaxed),
        paired,
        "idle startup must not dial the relay"
    );
    let mut reply = http
        .post(format!("{url}/responses"))
        .header(header::USER_AGENT, "codex_cli_rs/1.0")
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
    // A second process opens its own TLS session while inference is held.
    let discover = cmd(client.path())
        .args(["providers", "discover", "source"])
        .output()
        .await
        .unwrap();
    assert!(
        discover.status.success(),
        "{}",
        String::from_utf8_lossy(&discover.stderr)
    );
    assert!(frames.peak.load(Ordering::Relaxed) >= 2);
    let before = frames.host.load(Ordering::Relaxed);
    release.notify_one();
    body.extend_from_slice(&reply.bytes().await.unwrap());
    let text = String::from_utf8(body).unwrap();
    let count = frames.host.load(Ordering::Relaxed) - before;
    // Allow a few H2 control frames alongside the visible and tool batches.
    assert!(
        count < 20,
        "expected batching, saw {count} encrypted messages"
    );
    verify_events(&text);
    let usage = cmd(host.path())
        .args(["usage", "--turns", "--json"])
        .output()
        .await
        .unwrap();
    assert!(usage.status.success());
    let turns: Vec<Value> = serde_json::from_slice(&usage.stdout).unwrap();
    assert_eq!(turns[0]["client"], "Codex");
    history_turns(&http, &url, &frames, false).await;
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
    // Keep both endpoints registered, but send traffic over only one.
    assert_eq!(backup_frames.clients.load(Ordering::Relaxed), 0);
    primary.abort();
    let _ = primary.await;
    let rediscovered = cmd(client.path())
        .args(["providers", "discover", "source"])
        .output()
        .await
        .unwrap();
    assert!(rediscovered.status.success());
    assert!(backup_frames.clients.load(Ordering::Relaxed) > 0);
    // The existing receiver must also recover without another invitation.
    history_turns(&http, &url, &backup_frames, true).await;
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
