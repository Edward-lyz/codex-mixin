//! The personal AGY provider sends prompts through the Antigravity CLI's
//! `--resume` path, not HTTP: Mixin writes the conversation database the CLI
//! reopens. These tests stand in a fake `agy` binary on `PATH` that copies that
//! database out, so the prompt the CLI actually receives is asserted end to end
//! (gateway -> system prompt policy -> Gemini payload -> trajectory blob).

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;

mod common;

const MODEL: &str = "gemini-3.8-flash-high";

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
printf '{"event":"init","conversation_id":"%s"}\n' "$id"
printf '{"event":"result","result":{"status":"SUCCESS","finished_reason":"SUCCESS","response":"AGY_RESUME_OK"}}\n'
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
    let mut provider = codex_mixin::provider::ProviderPreset::Agy.create("agy", "");
    provider.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: MODEL.to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec![MODEL.to_owned()];
    provider.models_refreshed_at_ms = Some(1);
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
    }
}

async fn start_gateway(root: &Path, bin: &Path, capture: &Path) -> std::net::SocketAddr {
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
    let _gateway = Gateway(command.spawn().expect("spawn the gateway"));
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::net::TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err() {
        assert!(Instant::now() < deadline, "the gateway never listened");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    std::mem::forget(_gateway);
    address
}

#[tokio::test]
async fn agy_resume_trajectory_carries_packaged_prompt() {
    let root = tempfile::tempdir().expect("temporary root");
    let bin = install_fake_cli(root.path());
    let capture = root.path().join("capture");
    std::fs::create_dir_all(&capture).expect("create the capture directory");
    write_config(root.path());
    let address = start_gateway(root.path(), &bin, &capture).await;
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
