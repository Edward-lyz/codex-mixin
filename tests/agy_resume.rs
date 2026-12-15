//! The personal AGY provider sends prompts through the Antigravity CLI's
//! `--resume` path, not HTTP: Mixin writes the conversation database the CLI
//! reopens. These tests stand in a fake `agy` binary on `PATH` that copies that
//! database out, so the prompt the CLI actually receives is asserted end to end
//! (gateway -> system prompt policy -> Gemini payload -> trajectory blob).

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

mod common;

const MODEL: &str = "gemini-3.8-flash-high";
static GATEWAY_START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Minimal stream-json emitter: copies the resumed conversation database into
/// `MIXIN_TEST_AGY_CAPTURE`, then reports one successful turn.
const FAKE_AGY: &str = r#"#!/bin/sh
id=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --resume) id="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [ -z "$id" ]; then
  exit 0
fi
capture=${MIXIN_TEST_AGY_CAPTURE:-}
if [ -n "$capture" ]; then
  for database in "$HOME"/.gemini/antigravity-cli/conversations/*.db; do
    if [ -f "$database" ]; then
      cp "$database" "$capture/conversation.db"
    fi
  done
fi
input=$(cat)
delay=${MIXIN_TEST_AGY_DELAY:-0}
marker=${MIXIN_TEST_AGY_DELAY_MARKER:-}
if [ -n "$marker" ] && [ -n "$delay" ]; then
  case "$input" in
    *"$marker"*) sleep "$delay" ;;
  esac
fi
printf '{"event":"init","conversation_id":"%s"}\n' "$id"
result_delay=${MIXIN_TEST_AGY_RESULT_DELAY:-0}
if [ -n "$result_delay" ] && [ "$result_delay" != "0" ]; then
  sleep "$result_delay"
fi
printf '{"event":"result","result":{"status":"SUCCESS","finished_reason":"SUCCESS","response":"AGY_RESUME_OK","usage":{"input_tokens":3,"cache_read_tokens":3,"output_tokens":0}}}\n'
"#;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .expect("reserve a local port")
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

fn install_fake_cli(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("create the fake CLI directory");
    let cli = bin.join("agy");
    std::fs::write(&cli, FAKE_AGY).expect("write the fake CLI");
    codex_mixin::platform::make_private_executable(&cli).expect("mark the fake CLI executable");
    bin
}

fn write_config(root: &Path) -> PathBuf {
    write_config_with_warmup(root, None)
}

fn write_config_with_warmup(
    root: &Path,
    cache_warmup: Option<codex_mixin::provider::CacheWarmupPolicy>,
) -> PathBuf {
    let mut provider = codex_mixin::provider::ProviderPreset::Agy.create("agy", "");
    provider.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: MODEL.to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec![MODEL.to_owned()];
    provider.models_refreshed_at_ms = Some(1);
    provider.cache_warmup = cache_warmup;
    let config = codex_mixin::config::StoredGatewayConfig {
        providers: vec![provider],
        ..Default::default()
    };
    let path = root.join("config.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&config).expect("serialize the gateway config"),
    )
    .expect("write the gateway config");
    // The personal account keeps its access token outside the conversation; a
    // far-future expiry keeps the turn offline (no refresh request).
    let token = root.join("oauth/agy.json");
    std::fs::create_dir_all(token.parent().expect("oauth directory")).expect("create oauth dir");
    std::fs::write(
        &token,
        json!({
            "auth_method": "consumer",
            "token": {
                "access_token": "fixture-access-token",
                "token_type": "Bearer",
                "expiry": "2099-01-01T00:00:00Z",
            },
        })
        .to_string(),
    )
    .expect("write the AGY token");
    path
}

fn path_with(bin: &Path) -> std::ffi::OsString {
    let existing = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&existing)))
        .expect("compose PATH")
}

struct Gateway(tokio::process::Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
        // SIGKILL is synchronous, but the child must also be reaped; otherwise
        // a test leaving the runtime immediately can leave it running.
        for _ in 0..100 {
            match self.0.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }
}

async fn start_gateway(root: &Path, bin: &Path, capture: &Path) -> (Gateway, std::net::SocketAddr) {
    start_gateway_with_env(root, bin, capture, &[]).await
}

async fn start_gateway_with_env(
    root: &Path,
    bin: &Path,
    capture: &Path,
    environment: &[(&str, &str)],
) -> (Gateway, std::net::SocketAddr) {
    let _startup = GATEWAY_START.lock().await;
    let address: std::net::SocketAddr = format!("127.0.0.1:{}", free_port())
        .parse()
        .expect("parse the loopback address");
    let mut command = common::tokio_cli(root);
    command
        .env("PATH", path_with(bin))
        .env("MIXIN_TEST_AGY_CAPTURE", capture)
        .args(["serve", "--bind", &address.to_string(), "--no-client-sync"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    for (name, value) in environment {
        command.env(name, value);
    }
    let gateway = Gateway(command.spawn().expect("spawn the gateway"));
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::net::TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err() {
        assert!(Instant::now() < deadline, "the gateway never listened");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (gateway, address)
}

async fn get_json(suffix: &str, address: std::net::SocketAddr) -> serde_json::Value {
    reqwest::get(format!("http://{address}{suffix}"))
        .await
        .expect("GET the gateway endpoint")
        .error_for_status()
        .expect("gateway endpoint succeeds")
        .json()
        .await
        .expect("decode the gateway JSON")
}

fn write_http_config(
    root: &Path,
    base_url: &str,
    cache_warmup: codex_mixin::provider::CacheWarmupPolicy,
) -> PathBuf {
    let mut provider = codex_mixin::provider::ProviderPreset::Agy.create("agy", "fixture-key");
    provider.base_url = base_url.to_owned();
    provider.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: MODEL.to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec![MODEL.to_owned()];
    provider.models_refreshed_at_ms = Some(1);
    provider.cache_warmup = Some(cache_warmup);
    let config = codex_mixin::config::StoredGatewayConfig {
        providers: vec![provider],
        ..Default::default()
    };
    let path = root.join("config.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&config).expect("serialize the gateway config"),
    )
    .expect("write the gateway config");
    path
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_http_request(stream: &mut TcpStream) -> Option<String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the mock read timeout");
    let mut request = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        request.extend_from_slice(&chunk[..read]);
        let Some(header_end) = find_bytes(&request, b"\r\n\r\n") else {
            continue;
        };
        let header = String::from_utf8_lossy(&request[..header_end]);
        let content_length = header.split("\r\n").find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        });
        let body_start = header_end + 4;
        if request.len() >= body_start + content_length.unwrap_or(0) {
            return Some(String::from_utf8_lossy(&request[body_start..]).into_owned());
        }
    }
}

fn write_gemini_http_response(stream: &mut TcpStream) {
    let body = concat!(
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",",
        "\"parts\":[{\"text\":\"AGY_HTTP_OK\"}]},\"finishReason\":\"STOP\"}],",
        "\"usageMetadata\":{\"promptTokenCount\":3,\"cachedContentTokenCount\":3,",
        "\"candidatesTokenCount\":1}}\n\n",
        "data: [DONE]\n\n",
    );
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

struct AgyHttpMock {
    address: std::net::SocketAddr,
    bodies: Arc<Mutex<Vec<String>>>,
    stopped: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl AgyHttpMock {
    fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the AGY HTTP mock");
        listener
            .set_nonblocking(true)
            .expect("make the mock listener nonblocking");
        let address = listener.local_addr().expect("read the mock address");
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_bodies = Arc::clone(&bodies);
        let worker_stopped = Arc::clone(&stopped);
        let worker = std::thread::spawn(move || {
            while !worker_stopped.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if let Some(body) = read_http_request(&mut stream) {
                            worker_bodies
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(body);
                        }
                        write_gemini_http_response(&mut stream);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            address,
            bodies,
            stopped,
            worker: Some(worker),
        }
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Drop for AgyHttpMock {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[tokio::test]
async fn agy_resume_trajectory_carries_packaged_prompt() {
    let root = tempfile::tempdir().expect("temporary root");
    let bin = install_fake_cli(root.path());
    let capture = root.path().join("capture");
    std::fs::create_dir_all(&capture).expect("create the capture directory");
    write_config(root.path());
    let (_gateway, address) = start_gateway(root.path(), &bin, &capture).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .header("thread-id", "agy-resume-thread")
        .json(&json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "instructions": "CLIENT-INSTRUCTIONS-MARKER",
            "input": [
                {"type": "message", "role": "system", "content": "CLIENT-SYSTEM-MARKER"},
                {"type": "message", "role": "developer", "content": "CLIENT-DEVELOPER-MARKER"},
                {"type": "message", "role": "user", "content": "hello from the client"},
            ],
            "tools": [{
                "type": "function",
                "name": "exec_command",
                "description": "Run a shell command",
                "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}},
            }],
        }))
        .send()
        .await
        .expect("post the turn");
    let status = response.status();
    let output = response.text().await.expect("read the turn");
    assert!(status.is_success(), "{status}: {output}");
    assert!(output.contains("AGY_RESUME_OK"), "{output}");

    let database = std::fs::read(capture.join("conversation.db"))
        .expect("the CLI must reopen the conversation database Mixin wrote");
    assert!(
        contains(
            &database,
            "<identity>\nYou are Antigravity, a powerful agentic AI assistant"
        ),
        "the trajectory must carry the packaged Antigravity prompt"
    );
    assert!(
        contains(&database, "<code_quality>"),
        "the packaged prompt keeps its behaviour sections"
    );
    for marker in [
        "CLIENT-INSTRUCTIONS-MARKER",
        "CLIENT-SYSTEM-MARKER",
        "CLIENT-DEVELOPER-MARKER",
    ] {
        assert!(
            !contains(&database, marker),
            "client prompt text leaked into the trajectory: {marker}"
        );
    }
    assert!(
        contains(
            &database,
            "The client executes these tools. Use call_mcp_tool"
        ),
        "the tool bridge note must survive the prompt replacement"
    );
}

#[tokio::test]
async fn agy_cache_warmup_replays_and_records_its_turn() {
    let root = tempfile::tempdir().expect("temporary root");
    let bin = install_fake_cli(root.path());
    let capture = root.path().join("capture");
    std::fs::create_dir_all(&capture).expect("create the capture directory");
    write_config_with_warmup(
        root.path(),
        Some(codex_mixin::provider::CacheWarmupPolicy {
            enabled: true,
            interval_seconds: 30,
            max_duration_seconds: 180,
        }),
    );
    let (_gateway, address) = start_gateway(root.path(), &bin, &capture).await;

    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .header("thread-id", "agy-warmup-thread")
        .json(&json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [
                {"type": "message", "role": "user", "content": "warm this prefix"},
            ],
        }))
        .send()
        .await
        .expect("post the real turn");
    let status = response.status();
    let output = response.text().await.expect("read the real turn");
    assert!(status.is_success(), "{status}: {output}");
    assert!(output.contains("AGY_RESUME_OK"), "{output}");

    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let status = get_json("/v1/warmup", address).await;
        let warm = status["cache"].as_array().is_some_and(|cache| {
            cache.iter().any(|entry| {
                entry["provider_id"] == "agy"
                    && entry["kind"] == "agy"
                    && entry["last_cache_read_tokens"]
                        .as_u64()
                        .is_some_and(|tokens| tokens > 0)
            })
        });
        if warm {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "AGY warmup did not complete: {status}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let ledger = get_json("/v1/usage/turns?limit=50", address).await;
    let recorded = ledger.as_array().is_some_and(|turns| {
        turns.iter().any(|turn| {
            turn["client"] == "cache-warmup"
                && turn["provider_id"] == "agy"
                && turn["cache_read_tokens"]
                    .as_u64()
                    .is_some_and(|tokens| tokens > 0)
        })
    });
    assert!(
        recorded,
        "AGY warmup must use the normal turn ledger: {ledger}"
    );
}

#[tokio::test]
async fn agy_cache_warmup_stays_off_after_a_failed_real_turn() {
    let root = tempfile::tempdir().expect("temporary root");
    let bin = install_fake_cli(root.path());
    let capture = root.path().join("capture");
    std::fs::create_dir_all(&capture).expect("create the capture directory");
    write_config_with_warmup(
        root.path(),
        Some(codex_mixin::provider::CacheWarmupPolicy {
            enabled: true,
            interval_seconds: 30,
            max_duration_seconds: 180,
        }),
    );
    std::fs::remove_file(root.path().join("oauth/agy.json"))
        .expect("remove the fixture credential");
    let (_gateway, address) = start_gateway(root.path(), &bin, &capture).await;

    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .header("thread-id", "agy-failed-thread")
        .json(&json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [{"type": "message", "role": "user", "content": "fail this turn"}],
        }))
        .send()
        .await
        .expect("post the failing turn");
    assert!(
        !response.status().is_success(),
        "the fixture must fail without its credential"
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        let status = get_json("/v1/warmup", address).await;
        let failed = status["cache"].as_array().and_then(|cache| {
            cache.iter().find(|entry| {
                entry["provider_id"] == "agy"
                    && entry["stopped_reason"] == "real request did not complete successfully"
            })
        });
        if let Some(failed) = failed {
            break failed.clone();
        }
        assert!(
            Instant::now() < deadline,
            "the failed real turn must retire its warmup target: {status}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(status["next_due_at_ms"].is_null(), "{status}");
    assert!(status["last_run_at_ms"].is_null(), "{status}");

    let ledger = get_json("/v1/usage/turns?limit=50", address).await;
    assert!(
        !ledger
            .as_array()
            .is_some_and(|turns| { turns.iter().any(|turn| turn["client"] == "cache-warmup") }),
        "a failed real turn must not start a warmup: {ledger}"
    );
}

#[tokio::test]
async fn agy_cache_warmup_stays_off_after_a_cancelled_real_stream() {
    let root = tempfile::tempdir().expect("temporary root");
    let bin = install_fake_cli(root.path());
    let capture = root.path().join("capture");
    std::fs::create_dir_all(&capture).expect("create the capture directory");
    write_config_with_warmup(
        root.path(),
        Some(codex_mixin::provider::CacheWarmupPolicy {
            enabled: true,
            interval_seconds: 30,
            max_duration_seconds: 180,
        }),
    );
    let (_gateway, address) = start_gateway_with_env(
        root.path(),
        &bin,
        &capture,
        &[
            ("MIXIN_TEST_AGY_DELAY", "1"),
            ("MIXIN_TEST_AGY_DELAY_MARKER", "CANCEL_MARKER"),
            ("MIXIN_TEST_AGY_RESULT_DELAY", "5"),
        ],
    )
    .await;

    let mut response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .header("thread-id", "agy-cancelled-thread")
        .json(&json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [{"type": "message", "role": "user", "content": "CANCEL_MARKER"}],
        }))
        .send()
        .await
        .expect("post the cancellable turn");
    assert!(response.status().is_success());
    assert!(
        response
            .chunk()
            .await
            .expect("read the first downstream chunk")
            .is_some(),
        "the upstream must start its stream before the client cancels"
    );
    drop(response);

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        let status = get_json("/v1/warmup", address).await;
        let cancelled = status["cache"].as_array().and_then(|cache| {
            cache.iter().find(|entry| {
                entry["provider_id"] == "agy"
                    && entry["stopped_reason"] == "real request did not complete successfully"
            })
        });
        if let Some(cancelled) = cancelled {
            break cancelled.clone();
        }
        assert!(
            Instant::now() < deadline,
            "cancelling the downstream stream must retire its warmup target: {status}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(status["next_due_at_ms"].is_null(), "{status}");
    assert!(status["last_run_at_ms"].is_null(), "{status}");

    let ledger = get_json("/v1/usage/turns?limit=50", address).await;
    assert!(
        !ledger
            .as_array()
            .is_some_and(|turns| { turns.iter().any(|turn| turn["client"] == "cache-warmup") }),
        "a cancelled real turn must not start a warmup: {ledger}"
    );
}

#[tokio::test]
async fn agy_oversized_warmup_request_keeps_the_valid_session_slot() {
    let root = tempfile::tempdir().expect("temporary root");
    let bin = install_fake_cli(root.path());
    let capture = root.path().join("capture");
    std::fs::create_dir_all(&capture).expect("create the capture directory");
    write_config_with_warmup(
        root.path(),
        Some(codex_mixin::provider::CacheWarmupPolicy {
            enabled: true,
            interval_seconds: 30,
            max_duration_seconds: 180,
        }),
    );
    let (_gateway, address) = start_gateway(root.path(), &bin, &capture).await;
    let client = reqwest::Client::new();

    for (thread, input) in [
        ("agy-small-thread", "small prompt".to_owned()),
        ("agy-oversized-thread", "x".repeat(8 * 1024 * 1024 + 4096)),
    ] {
        let response = client
            .post(format!("http://{address}/v1/responses"))
            .header("thread-id", thread)
            .json(&json!({
                "model": format!("{MODEL}-agy"),
                "stream": true,
                "input": [{"type": "message", "role": "user", "content": input}],
            }))
            .send()
            .await
            .expect("post the real turn");
        let status = response.status();
        let output = response.text().await.expect("read the real turn");
        assert!(status.is_success(), "{status}: {output}");
    }

    let status = get_json("/v1/warmup", address).await;
    let cache = status["cache"]
        .as_array()
        .expect("the warmup cache must be an array");
    let oversized = cache
        .iter()
        .find(|entry| entry["skipped_too_large"] == true)
        .unwrap_or_else(|| panic!("the oversized request must stay visible: {status}"));
    assert!(oversized["next_due_at_ms"].is_null(), "{oversized}");
    assert!(
        oversized["last_error"]
            .as_str()
            .is_some_and(|error| error.contains("8 MiB")),
        "{oversized}"
    );
    assert!(
        cache.iter().any(|entry| {
            entry["skipped_too_large"] == false
                && entry["request_bytes"]
                    .as_u64()
                    .is_some_and(|bytes| bytes < 8 * 1024 * 1024)
                && entry["next_due_at_ms"].is_u64()
        }),
        "the oversized request must not evict the valid session: {status}"
    );
}

#[tokio::test]
async fn agy_tool_image_alone_selects_http_and_preserves_responses_text() {
    let root = tempfile::tempdir().unwrap();
    let bin = install_fake_cli(root.path());
    let capture = root.path().join("capture");
    std::fs::create_dir_all(&capture).unwrap();
    let mock = AgyHttpMock::spawn();
    write_http_config(
        root.path(),
        &format!("http://{}", mock.address),
        codex_mixin::provider::CacheWarmupPolicy {
            enabled: false,
            interval_seconds: 30,
            max_duration_seconds: 180,
        },
    );
    let (_gateway, address) = start_gateway(root.path(), &bin, &capture).await;
    // Generated transparent 64x64 PNG. No other option should force HTTP.
    let png = "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAYAAACqaXHeAAAAJ0lEQVR42u3BAQ0AAADCoPdPbQ43oAAAAAAAAAAAAAAAAAAAAIB3A0BAAAGveg7oAAAAAElFTkSuQmCC";
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .json(&json!({
            "model": format!("{MODEL}-agy"), "stream": true,
            "input": [
                {"type":"message","role":"user","content":"inspect"},
                {"type":"function_call","name":"inspect","arguments":"{}","call_id":"shot"},
                {"type":"function_call_output","call_id":"shot","output":[
                    {"type":"input_text","text":"caption.png"},
                    {"type":"input_image","image_url":format!("data:image/png;base64,{png}")},
                    {"type":"input_text","text":"done"}
                ]}
            ]
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let output = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {output}");
    assert!(output.contains("AGY_HTTP_OK"), "{output}");
    let bodies = mock.bodies();
    let sent: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let request = sent.get("request").unwrap_or(&sent);
    let result = request["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|turn| turn["parts"].as_array().unwrap())
        .find_map(|part| part.get("functionResponse"))
        .unwrap();
    assert_eq!(result["id"], "shot");
    assert_eq!(result["response"]["output"], "caption.png\ndone");
    assert_eq!(
        result["parts"],
        json!([{"inlineData":{"mimeType":"image/png","data":png}}])
    );
}

#[tokio::test]
async fn agy_http_fallback_replays_the_warmup_payload() {
    let root = tempfile::tempdir().expect("temporary root");
    let bin = install_fake_cli(root.path());
    let capture = root.path().join("capture");
    std::fs::create_dir_all(&capture).expect("create the capture directory");
    let mock = AgyHttpMock::spawn();
    write_http_config(
        root.path(),
        &format!("http://{}", mock.address),
        codex_mixin::provider::CacheWarmupPolicy {
            enabled: true,
            interval_seconds: 30,
            max_duration_seconds: 180,
        },
    );
    let (_gateway, address) = start_gateway(root.path(), &bin, &capture).await;

    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .header("thread-id", "agy-http-thread")
        .json(&json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "max_output_tokens": 32,
            "temperature": 0.2,
            "input": [{"type": "message", "role": "user", "content": "HTTP_SEED_MARKER"}],
        }))
        .send()
        .await
        .expect("post the HTTP-backed turn");
    let status = response.status();
    let output = response.text().await.expect("read the HTTP-backed turn");
    assert!(status.is_success(), "{status}: {output}");
    assert!(output.contains("AGY_HTTP_OK"), "{output}");

    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let status = get_json("/v1/warmup", address).await;
        let warm = status["cache"].as_array().is_some_and(|cache| {
            cache.iter().any(|entry| {
                entry["provider_id"] == "agy"
                    && entry["kind"] == "agy"
                    && entry["last_cache_read_tokens"]
                        .as_u64()
                        .is_some_and(|tokens| tokens > 0)
            })
        });
        if warm {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the HTTP fallback warmup did not complete: {status}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let bodies = mock.bodies();
    assert!(
        bodies
            .iter()
            .any(|body| body.contains("Reply with exactly OK")
                && body.contains("\"temperature\":0.2")
                && body.contains("\"maxOutputTokens\":16")),
        "the warmup must retain the HTTP generation options: {bodies:?}"
    );
    let ledger = get_json("/v1/usage/turns?limit=50", address).await;
    assert!(
        ledger.as_array().is_some_and(|turns| {
            turns.iter().any(|turn| {
                turn["client"] == "cache-warmup"
                    && turn["provider_id"] == "agy"
                    && turn["cache_read_tokens"]
                        .as_u64()
                        .is_some_and(|tokens| tokens > 0)
            })
        }),
        "the HTTP warmup must use the normal ledger: {ledger}"
    );
}

#[tokio::test]
async fn agy_cache_warmup_yields_a_worker_to_real_requests() {
    let root = tempfile::tempdir().expect("temporary root");
    let bin = install_fake_cli(root.path());
    let capture = root.path().join("capture");
    std::fs::create_dir_all(&capture).expect("create the capture directory");
    write_config_with_warmup(
        root.path(),
        Some(codex_mixin::provider::CacheWarmupPolicy {
            enabled: true,
            interval_seconds: 30,
            max_duration_seconds: 180,
        }),
    );
    let (_gateway, address) = start_gateway_with_env(
        root.path(),
        &bin,
        &capture,
        &[
            ("MIXIN_TEST_AGY_DELAY", "12"),
            ("MIXIN_TEST_AGY_DELAY_MARKER", "HOLD_WORKER"),
        ],
    )
    .await;
    let started = Instant::now();
    let client = reqwest::Client::new();

    tokio::time::sleep(Duration::from_millis(13_500)).await;
    let response = client
        .post(format!("http://{address}/v1/responses"))
        .header("thread-id", "agy-seed-thread")
        .json(&json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [{"type": "message", "role": "user", "content": "seed a warmup target"}],
        }))
        .send()
        .await
        .expect("post the seed turn");
    let status = response.status();
    let output = response.text().await.expect("read the seed turn");
    assert!(status.is_success(), "{status}: {output}");

    tokio::time::sleep_until(tokio::time::Instant::from_std(
        started + Duration::from_secs(35),
    ))
    .await;
    let mut holds = Vec::new();
    for index in 0..3 {
        let client = client.clone();
        holds.push(tokio::spawn(async move {
            let response = client
                .post(format!("http://{address}/v1/responses"))
                .header("thread-id", format!("agy-hold-{index}"))
                .json(&json!({
                    "model": format!("{MODEL}-agy"),
                    "stream": true,
                    "input": [{
                        "type": "message",
                        "role": "user",
                        "content": format!("HOLD_WORKER {index}"),
                    }],
                }))
                .send()
                .await
                .expect("post a holding turn");
            (response.status(), response.text().await.unwrap_or_default())
        }));
    }

    let deferred_deadline = started + Duration::from_secs(47);
    let deferred = loop {
        let status = get_json("/v1/warmup", address).await;
        let deferred = status["cache"].as_array().and_then(|cache| {
            cache
                .iter()
                .find(|entry| entry["last_error"] == "postponed while real AGY workers are busy")
        });
        if let Some(deferred) = deferred {
            break deferred.clone();
        }
        assert!(
            Instant::now() < deferred_deadline,
            "the warmup must be postponed while three real workers are busy: {status}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(
        deferred["last_error"],
        "postponed while real AGY workers are busy"
    );

    tokio::time::sleep_until(tokio::time::Instant::from_std(
        started + Duration::from_millis(46_000),
    ))
    .await;
    let response = client
        .post(format!("http://{address}/v1/responses"))
        .header("thread-id", "agy-fourth-real-thread")
        .json(&json!({
            "model": format!("{MODEL}-agy"),
            "stream": true,
            "input": [{
                "type": "message",
                "role": "user",
                "content": "HOLD_WORKER fourth",
            }],
        }))
        .send()
        .await
        .expect("post the fourth real turn");
    assert!(
        response.status().is_success(),
        "the warmup must leave a worker for the fourth real request: {}",
        response.status()
    );
    drop(response);
    for hold in holds {
        hold.abort();
    }
}
