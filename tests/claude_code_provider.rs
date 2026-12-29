//! The Claude Code provider drives the local `claude` CLI. A scripted CLI on
//! PATH runs inside a real PTY, writes captured SSE and calls the gateway's MCP
//! bridge, so the test covers discovery, the tool round trip and process
//! reuse through the real binary.
#![cfg(unix)]

use std::fs;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;
use common::Gateway;

const MODEL: &str = "claude-sonnet-5-5-claude-code";

const FAKE_CLAUDE: &str = r#"#!/usr/bin/env node
const readline = require('readline');
const args = process.argv.slice(2);
if (args.includes('-p') || args.includes('--print')) throw Error('headless Claude must not run');
// Safe mode makes the real CLI ignore --mcp-config, so the model never sees the
// tools and prints its calls as plain text.
if (args.includes('--safe-mode')) throw Error('safe mode ignores --mcp-config');
const url = JSON.parse(args[args.indexOf('--mcp-config') + 1]).mcpServers.mixin.url;
let turns = 0;
let rpc = 0;
const fs = require('fs');
if (!process.stdin.isTTY || !process.stdout.isTTY) throw Error('interactive terminal required');
const out = value => fs.appendFileSync(process.env.CODEX_MIXIN_CLAUDE_TAP, JSON.stringify(value) + '\n');
process.stdout.write('❯ ');
process.stdin.setRawMode(true);
const ev = (event) => out({ type: 'stream_event', event, parent_tool_use_id: null });
const mcp = async (method, params) => {
  const reply = await fetch(url, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id: ++rpc, method, params }),
  });
  return (await reply.json()).result;
};
function message(blocks, stop) {
  ev({ type: 'message_start', message: { id: `msg_${turns}_${stop}`, type: 'message', role: 'assistant', model: 'fake', content: [], stop_reason: null, usage: { input_tokens: 3, cache_read_input_tokens: 3, output_tokens: 0 } } });
  blocks.forEach((block, index) => {
    if (block.type === 'text') {
      ev({ type: 'content_block_start', index, content_block: { type: 'text', text: '' } });
      ev({ type: 'content_block_delta', index, delta: { type: 'text_delta', text: block.text } });
    } else {
      ev({ type: 'content_block_start', index, content_block: { type: 'tool_use', id: block.id, name: block.name, input: {} } });
      ev({ type: 'content_block_delta', index, delta: { type: 'input_json_delta', partial_json: JSON.stringify(block.input) } });
    }
    ev({ type: 'content_block_stop', index });
  });
  ev({ type: 'message_delta', delta: { stop_reason: stop }, usage: { output_tokens: 5 } });
  ev({ type: 'message_stop' });
}
out({ tap: 'on' });
const resetAt = Math.floor(Date.now() / 1000) + 3600;
const limits = { 'anthropic-ratelimit-unified-5h-utilization': '0.35', 'anthropic-ratelimit-unified-5h-reset': String(resetAt), 'anthropic-ratelimit-unified-7d-utilization': '0.05', 'anthropic-ratelimit-unified-7d-reset': String(resetAt + 86400) };
out({ type: 'system', subtype: 'init' });
const onInput = async text => {
  text = text.trim();
  turns += 1;
  const rate = text.includes('five-hour only')
    ? Object.fromEntries(Object.entries(limits).filter(([name]) => name.includes('-5h-')))
    : limits;
  out({ rate });
  if (text.includes('Reply with exactly OK')) {
    message([{ type: 'text', text: 'OK' }], 'end_turn');
    return;
  }
  if (turns === 1) {
    await mcp('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'fake', version: '1' } });
    const name = (await mcp('tools/list', {})).tools[0].name;
    message([{ type: 'tool_use', id: 'toolu_fake_1', name: `mcp__mixin__${name}`, input: { cmd: 'echo hi' } }], 'tool_use');
    const result = await mcp('tools/call', { name, arguments: { cmd: 'echo hi' } });
    message([{ type: 'text', text: `tool said: ${result.content[0].text} ${text.includes('<history>') ? 'buried' : 'direct'}` }], 'end_turn');
  } else {
    message([{ type: 'text', text: `process turn ${turns}: ${text}` }], 'end_turn');
  }
};
let buffer = '';
let input = '';
let pastes = 0;
process.stdin.on('data', bytes => {
  buffer += bytes.toString();
  while (buffer.length) {
    if (buffer.startsWith('\r')) {
      buffer = buffer.slice(1);
      const text = input;
      input = '';
      onInput(text).catch(() => process.exit(1));
      continue;
    }
    const start = buffer.indexOf('\x1b[200~');
    const end = buffer.indexOf('\x1b[201~');
    if (start < 0 || end < 0) return;
    input += buffer.slice(start + 6, end);
    buffer = buffer.slice(end + 6);
    // Replay the folded marker captured when the terminal split it before '#'.
    // A turn can paste several blocks before Enter; acknowledge each new ID.
    process.stdout.write(`\r\n[Pasted text\r\n#${++pastes} +32 lines]\r\n`);
  }
});
"#;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .unwrap()
        .port()
}

fn install_fake_cli(root: &Path) -> std::path::PathBuf {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let cli = bin.join("claude");
    std::fs::write(&cli, FAKE_CLAUDE).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    // An interactive login leaves this credential file behind.
    let login = root.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(login.parent().unwrap()).unwrap();
    if !login.exists() {
        std::fs::write(&login, r#"{"claudeAiOauth":{"refreshToken":"refresh"}}"#).unwrap();
    }
    bin
}

async fn request(
    address: SocketAddr,
    model: &str,
    input: &[Value],
) -> (reqwest::StatusCode, String) {
    let body = json!({
        "model": model,
        "stream": true,
        "instructions": "You are a coding agent.",
        "input": input,
        "tools": [{
            "type": "function",
            "name": "exec_command",
            "description": "Run a shell command",
            "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}},
        }],
    });
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .header("thread-id", "claude-code-thread")
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    (status, text)
}

async fn turn(address: SocketAddr, input: &[Value]) -> Vec<Value> {
    let (status, text) = request(address, MODEL, input).await;
    assert!(status.is_success(), "Claude Code turn failed: {text}");
    let events: Vec<Value> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.failed"),
        "Claude Code turn failed: {text}"
    );
    events
        .into_iter()
        .filter(|event| event["type"] == "response.output_item.done")
        .map(|event| event["item"].clone())
        .collect()
}

fn output_text(items: &[Value]) -> String {
    items
        .iter()
        .filter(|item| item["type"] == "message")
        .flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
        .filter_map(|part| part["text"].as_str().map(str::to_owned))
        .collect()
}

fn write_claude_config(root: &Path) {
    let mut provider = codex_mixin::provider::ProviderPreset::ClaudeCode.create("claude-code", "");
    provider.cached_models = vec![codex_mixin::provider::ProviderModel {
        id: "claude-sonnet-5-5".to_owned(),
        ..Default::default()
    }];
    provider.selected_models = vec!["claude-sonnet-5-5".to_owned()];
    provider.models_refreshed_at_ms = Some(1);
    provider.cache_warmup = Some(codex_mixin::provider::CacheWarmupPolicy {
        enabled: true,
        interval_seconds: 30,
        max_duration_seconds: 180,
    });
    codex_mixin::config::save_stored_config_to_path(
        &root.join("config.json"),
        &codex_mixin::config::StoredGatewayConfig {
            providers: vec![provider],
            ..Default::default()
        },
    )
    .unwrap();
}

#[tokio::test]
async fn removing_a_named_claude_code_provider_cleans_its_profile_after_key_clear() {
    let root = tempfile::tempdir().unwrap();
    let mut default =
        codex_mixin::provider::ProviderPreset::ClaudeCode.create("claude-code", "user-token");
    let mut named =
        codex_mixin::provider::ProviderPreset::ClaudeCode.create("claude-work", "account-token");
    let named_model = "claude-sonnet-5-5-claude-work";
    // Keep background model discovery from starting the CLI before the
    // request under test.
    let no_refresh = Some(codex_mixin::provider::ModelRefreshPolicy {
        enabled: false,
        interval_seconds: 3600,
    });
    default.model_refresh = no_refresh;
    named.model_refresh = no_refresh;
    default.models_refreshed_at_ms = Some(1);
    named.models_refreshed_at_ms = Some(1);
    codex_mixin::config::save_stored_config_to_path(
        &root.path().join("config.json"),
        &codex_mixin::config::StoredGatewayConfig {
            providers: vec![default, named],
            ..Default::default()
        },
    )
    .unwrap();
    let named_profile = root.path().join("oauth/claude-code/claude-work");
    let default_profile = root.path().join("oauth/claude-code/claude-code");
    fs::create_dir_all(&named_profile).unwrap();
    fs::write(named_profile.join(".claude.json"), "{}").unwrap();
    fs::create_dir_all(&default_profile).unwrap();

    let cleared = common::cli(root.path())
        .args([
            "--no-tui",
            "--json-errors",
            "providers",
            "update",
            "claude-work",
            "--clear-key",
        ])
        .output()
        .unwrap();
    assert!(
        cleared.status.success(),
        "{}",
        String::from_utf8_lossy(&cleared.stderr)
    );

    let bin = install_fake_cli(root.path());
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let tap = root.path().join("claude-tap.jsonl");
    let address: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let mut command = common::tokio_cli(root.path());
    command
        .env("PATH", path)
        .env("CODEX_MIXIN_CLAUDE_TAP", &tap)
        .args(["serve", "--bind", &address.to_string(), "--no-client-sync"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let gateway = Gateway(command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(15);
    while TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err() {
        assert!(Instant::now() < deadline, "gateway did not listen");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let input = vec![json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": "Reply with exactly OK"}],
    })];
    let (status, body) = request(address, named_model, &input).await;
    assert_eq!(
        status,
        reqwest::StatusCode::BAD_GATEWAY,
        "a cleared named Claude provider must reject the request: {body}"
    );
    assert!(
        body.contains("claude-work") && body.contains("not signed in"),
        "the error must name the signed-out provider: {body}"
    );
    assert!(
        !tap.exists(),
        "the request fell back to the default Claude login"
    );
    drop(gateway);

    let removed = common::cli(root.path())
        .args([
            "--no-tui",
            "--json-errors",
            "providers",
            "remove",
            "claude-work",
        ])
        .output()
        .unwrap();
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(!named_profile.exists(), "named provider profile remained");
    assert!(
        default_profile.exists(),
        "the default provider profile was removed"
    );
}

async fn warmup_status(address: SocketAddr) -> Value {
    reqwest::get(format!("http://{address}/v1/warmup"))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn cache_warmup_ledger(address: SocketAddr) -> Vec<Value> {
    reqwest::get(format!("http://{address}/v1/usage/turns?limit=50"))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn claude_code_cache_warmup_repeats_and_records_its_turn() {
    let root = tempfile::tempdir().unwrap();
    write_claude_config(root.path());
    let bin = install_fake_cli(root.path());
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let address: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let mut command = common::tokio_cli(root.path());
    command
        .env("PATH", path)
        .env(
            "CODEX_MIXIN_CLAUDE_TAP",
            root.path().join("claude-tap.jsonl"),
        )
        .args(["serve", "--bind", &address.to_string(), "--no-client-sync"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let _gateway = Gateway(command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(15);
    while TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err() {
        assert!(Instant::now() < deadline, "gateway did not listen");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let input = vec![json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": "warm this prefix"}],
    })];
    let real = turn(address, &input).await;
    assert!(
        real.iter().any(|item| item["type"] == "function_call"),
        "the real turn must establish a replayable request"
    );

    let deadline = Instant::now() + Duration::from_secs(90);
    let first_run = loop {
        let status = warmup_status(address).await;
        let cache = status["cache"].as_array().cloned().unwrap_or_default();
        if let Some(entry) = cache.iter().find(|entry| {
            entry["provider_id"] == "claude-code"
                && entry["kind"] == "claude_code"
                && entry["last_cache_read_tokens"]
                    .as_u64()
                    .is_some_and(|tokens| tokens > 0)
        }) {
            break entry["last_run_at_ms"]
                .as_u64()
                .expect("warmup run timestamp");
        }
        assert!(
            Instant::now() < deadline,
            "warmup did not complete: {status}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    };

    let ledger = cache_warmup_ledger(address).await;
    assert!(
        ledger.iter().any(|turn| {
            turn["client"] == "cache-warmup"
                && turn["provider_id"] == "claude-code"
                && turn["cache_read_tokens"]
                    .as_u64()
                    .is_some_and(|tokens| tokens > 0)
        }),
        "warmup must use the normal turn ledger: {ledger:?}"
    );

    let deadline = Instant::now() + Duration::from_secs(75);
    loop {
        let status = warmup_status(address).await;
        let repeated = status["cache"].as_array().is_some_and(|cache| {
            cache.iter().any(|entry| {
                entry["provider_id"] == "claude-code"
                    && entry["kind"] == "claude_code"
                    && entry["last_run_at_ms"]
                        .as_u64()
                        .is_some_and(|run| run > first_run)
            })
        });
        if repeated {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "warmup did not repeat on its interval: {status}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn start_claude_gateway(root: &Path) -> (Gateway, SocketAddr, std::ffi::OsString) {
    let bin = install_fake_cli(root);
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let address: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let mut command = common::tokio_cli(root);
    command
        .env("PATH", &path)
        .args(["serve", "--bind", &address.to_string(), "--no-client-sync"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let gateway = Gateway(command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(15);
    while TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err() {
        assert!(Instant::now() < deadline, "gateway did not listen");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    (gateway, address, path)
}

#[tokio::test]
async fn claude_code_login_serves_tool_turns_on_one_cli_process() {
    let root = tempfile::tempdir().unwrap();
    let (_gateway, address, _) = start_claude_gateway(root.path()).await;
    let mut input = vec![json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": "run echo hi"}],
    })];
    // The gateway appends its context note after the user's own message; the
    // request must still reach Claude as the latest input, not as history.
    let mut opening = input.clone();
    opening.push(json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": "<context_state>ok</context_state>"}],
    }));
    let first = turn(address, &opening).await;
    let call = first
        .iter()
        .find(|item| item["type"] == "function_call")
        .expect("the CLI's MCP tool call reaches the client");
    assert_eq!(call["name"], "exec_command");
    assert_eq!(call["call_id"], "toolu_fake_1");
    assert_eq!(
        serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap(),
        json!({"cmd": "echo hi"})
    );

    input.extend([
        json!({"type": "function_call", "call_id": "toolu_fake_1", "name": "exec_command", "arguments": "{\"cmd\":\"echo hi\"}"}),
        json!({"type": "function_call_output", "call_id": "toolu_fake_1", "output": "hello-output"}),
    ]);
    // The gateway's own note follows the tool result; it must not become a turn.
    let mut resumed = input.clone();
    resumed.push(json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": "<context_state>ok</context_state>"}],
    }));
    let second = turn(address, &resumed).await;
    assert_eq!(output_text(&second), "tool said: hello-output direct");

    input.extend([
        json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "tool said: hello-output"}]}),
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "again"}]}),
    ]);
    let third = turn(address, &input).await;
    assert_eq!(output_text(&third), "process turn 2: again");
}

async fn quota_rows(root: &Path, path: &std::ffi::OsStr) -> Vec<Value> {
    let output = common::tokio_cli(root)
        .env("PATH", path)
        .args(["--no-tui", "quota", "--provider", "claude-code", "--json"])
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

async fn allowance_turn(address: SocketAddr, text: &str) {
    let input = [json!({
        "type": "message", "role": "user",
        "content": [{"type": "input_text", "text": format!("Reply with exactly OK ({text})")}]
    })];
    assert_eq!(output_text(&turn(address, &input).await), "OK");
}

// The stream need not wait for the snapshot to reach disk.
async fn next_snapshot(path: &Path, after: i64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(bytes) = fs::read(path) {
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            if value["captured_at_ms"].as_i64().unwrap() > after {
                return value;
            }
        }
        assert!(Instant::now() < deadline, "allowance was never saved");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn set_account(root: &Path, account: &str) {
    let profile = root.join("home/.claude");
    fs::create_dir_all(&profile).unwrap();
    fs::write(
        profile.join(".claude.json"),
        json!({"oauthAccount": {"accountUuid": account}}).to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn claude_quota_reserve_respects_the_account_and_reset_without_rounding() {
    let root = tempfile::tempdir().unwrap();
    let snapshot = root.path().join("oauth/claude-code-limits.json");
    set_account(root.path(), "synthetic-account-a");
    let (_gateway, address, path) = start_claude_gateway(root.path()).await;
    allowance_turn(address, "both windows").await;
    let mut value = next_snapshot(&snapshot, 0).await;
    value["windows"]["seven_day"]["utilization"] = json!(0.99);
    fs::write(&snapshot, value.to_string()).unwrap();
    let input = [json!({"role":"user","content":"Reply with exactly OK"})];
    let (status, body) = request(address, MODEL, &input).await;
    assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
        "insufficient_quota"
    );
    assert_eq!(quota_rows(root.path(), &path).await[1]["remaining"], 1.0);
    value["windows"]["seven_day"]["reset"] = json!(1);
    value["windows"]["five_hour"]["utilization"] = json!(0.9899);
    fs::write(&snapshot, value.to_string()).unwrap();
    allowance_turn(address, "reset").await;
    let mut newer = next_snapshot(&snapshot, value["captured_at_ms"].as_i64().unwrap()).await;
    newer["windows"]["five_hour"]["utilization"] = json!(1.0);
    fs::write(&snapshot, newer.to_string()).unwrap();
    set_account(root.path(), "synthetic-account-b");
    allowance_turn(address, "another account").await;
}

#[tokio::test]
async fn partial_reply_keeps_only_this_accounts_active_week_with_its_capture_time() {
    let root = tempfile::tempdir().unwrap();
    let snapshot = root.path().join("oauth/claude-code-limits.json");
    set_account(root.path(), "synthetic-account-a");
    let (gateway, address, _) = start_claude_gateway(root.path()).await;
    allowance_turn(address, "both windows").await;
    let initial = next_snapshot(&snapshot, 0).await;
    assert!(!initial.to_string().contains("synthetic-account-a"));
    let captured = initial["captured_at_ms"].as_i64().unwrap();
    let week_reset = initial["windows"]["seven_day"]["reset"].as_f64().unwrap() as i64;
    drop(gateway);

    // On restart the first reply can report only the five-hour allowance
    // (yetone/magpie 980a4b98). The week must not be dated as a new reading.
    let (gateway, address, path) = start_claude_gateway(root.path()).await;
    let mut latest = captured;
    for _ in 0..2 {
        allowance_turn(address, "five-hour only").await;
        let current = next_snapshot(&snapshot, latest).await;
        latest = current["captured_at_ms"].as_i64().unwrap();
        let rows = quota_rows(root.path(), &path).await;
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0]["quota_id"], "five_hour");
        assert_eq!(rows[0]["used"], 35.0);
        assert_eq!(rows[0]["window_seconds"], 18_000);
        let observed =
            chrono::DateTime::parse_from_rfc3339(rows[0]["stale_at"].as_str().unwrap()).unwrap();
        assert_eq!(observed.timestamp_millis(), latest);
        assert_eq!(rows[1]["quota_id"], "seven_day");
        assert_eq!(rows[1]["remaining"], 95.0);
        assert_eq!(rows[1]["window_seconds"], 604_800);
        assert_eq!(
            rows[1]["reset_at"],
            chrono::DateTime::from_timestamp(week_reset, 0)
                .unwrap()
                .to_rfc3339()
        );
        assert_eq!(
            rows[1]["stale_at"],
            chrono::DateTime::from_timestamp_millis(captured)
                .unwrap()
                .to_rfc3339()
        );
    }
    drop(gateway);

    set_account(root.path(), "synthetic-account-b");
    let (_gateway, address, path) = start_claude_gateway(root.path()).await;
    let cold = quota_rows(root.path(), &path).await;
    assert_eq!(cold.len(), 1);
    assert!(cold[0]["value"].is_null() && cold[0]["error"].is_string());
    allowance_turn(address, "five-hour only").await;
    let mut current = next_snapshot(&snapshot, latest).await;
    assert!(current["windows"]["seven_day"].is_null());
    let rows = quota_rows(root.path(), &path).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["quota_id"], "five_hour");

    // A matching owner is still insufficient if the old period has ended.
    latest = current["captured_at_ms"].as_i64().unwrap();
    current["windows"]["seven_day"] = json!({
        "utilization": 0.25, "reset": chrono::Utc::now().timestamp() - 60
    });
    fs::write(&snapshot, current.to_string()).unwrap();
    allowance_turn(address, "five-hour only").await;
    let current = next_snapshot(&snapshot, latest).await;
    assert!(current["windows"]["seven_day"].is_null());
}

#[tokio::test]
async fn refresh_only_logins_are_isolated_and_lock_contention_does_not_hold_up_the_stream() {
    let root = tempfile::tempdir().unwrap();
    let snapshot = root.path().join("oauth/claude-code-limits.json");
    let (gateway, address, path) = start_claude_gateway(root.path()).await;
    allowance_turn(address, "both windows").await;
    let initial = next_snapshot(&snapshot, 0).await;
    assert_eq!(quota_rows(root.path(), &path).await.len(), 2);
    assert!(!initial.to_string().contains("refresh"));
    drop(gateway);
    // Both accounts lack an account UUID. B must not see A's weekly
    // allowance on cold start or after B's first partial reply.
    fs::write(
        root.path().join("home/.claude/.credentials.json"),
        r#"{"claudeAiOauth":{"refreshToken":"synthetic-refresh-b"}}"#,
    )
    .unwrap();
    let cold = quota_rows(root.path(), &path).await;
    assert_eq!(cold.len(), 1);
    assert!(cold[0]["value"].is_null() && cold[0]["error"].is_string());
    let (_gateway, address, path) = start_claude_gateway(root.path()).await;
    allowance_turn(address, "five-hour only").await;
    let current = next_snapshot(&snapshot, initial["captured_at_ms"].as_i64().unwrap()).await;
    assert!(!current.to_string().contains("synthetic-refresh-b"));
    assert!(current["windows"]["seven_day"].is_null());
    let rows = quota_rows(root.path(), &path).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["quota_id"], "five_hour");

    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(snapshot.with_extension("lock"))
        .unwrap();
    lock.lock().unwrap();
    tokio::time::timeout(
        Duration::from_secs(12),
        allowance_turn(address, "both windows"),
    )
    .await
    .expect("stream waited on a contended allowance lock");
    drop(lock);
}

#[tokio::test]
async fn claude_code_allowance_from_replies_reaches_quota() {
    let root = tempfile::tempdir().unwrap();
    let snapshot = root.path().join("oauth/claude-code-limits.json");
    let (_gateway, address, path) = start_claude_gateway(root.path()).await;
    allowance_turn(address, "both windows").await;
    let mut measured = next_snapshot(&snapshot, 0).await;
    let rows = quota_rows(root.path(), &path).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["quota_id"], "five_hour");
    assert_eq!(rows[0]["used"], 35.0);
    assert_eq!(rows[0]["remaining"], 65.0);
    assert_eq!(rows[1]["used"], 5.0);

    // Before a new reply arrives there is no reading for the next week.
    measured["windows"]["seven_day"]["reset"] = json!(chrono::Utc::now().timestamp() - 60);
    fs::write(&snapshot, measured.to_string()).unwrap();
    let rows = quota_rows(root.path(), &path).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["quota_id"], "five_hour");

    // A missing measurement cannot stand in for a reported zero.
    measured["windows"]["five_hour"]["utilization"] = Value::Null;
    measured["windows"]["seven_day"] = json!({"utilization": 0.0, "reset": 0});
    fs::write(&snapshot, measured.to_string()).unwrap();
    let rows = quota_rows(root.path(), &path).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["quota_id"], "seven_day");
    assert_eq!(rows[0]["used"], 0.0);
    assert_eq!(rows[0]["reset_at"], Value::Null);

    // A legacy snapshot has no proof that it belongs to the active login.
    measured.as_object_mut().unwrap().remove("owner");
    fs::write(&snapshot, measured.to_string()).unwrap();
    let rows = quota_rows(root.path(), &path).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["value"].is_null() && rows[0]["error"].is_string());
}
