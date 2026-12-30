//! Hermetic launcher for the real `codex-mixin` binary.
//!
//! Every integration test that runs the binary must build its `Command`
//! here. The CLI manages OS-global state (startup service, daemon, client
//! configs); an unisolated child would address the developer's real gateway.
//! Callers may override any variable afterwards, but never the service id.

#![allow(dead_code)]

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const BINARY: &str = env!("CARGO_BIN_EXE_codex-mixin");
const DEAD_PROXY: &str = "http://127.0.0.1:9";

/// Point `command` entirely at `root`: home, Codex home, gateway config,
/// runtime/daemon files, XDG/AppData dirs, a unique startup-service identity
/// and a dead outbound proxy (loopback stays reachable for fixtures).
pub fn isolate(command: &mut Command, root: &Path) {
    codex_mixin::platform::set_home_env(command, &root.join("home"));
    let mut hasher = DefaultHasher::new();
    root.hash(&mut hasher);
    let service_id = format!("test-{}-{:x}", std::process::id(), hasher.finish());
    command
        .env("CODEX_HOME", root.join("codex"))
        // Error text otherwise follows the developer's system language.
        .env("CODEX_MIXIN_LANG", "en")
        // DSH_HOME overrides HOME for the DSH client, so a test run inside DSH
        // would otherwise rewrite the developer's real DSH profile.
        .env("DSH_HOME", root.join("home").join(".dsh"))
        // Grok discovers Claude Code hooks and resolves its model from
        // `$GROK_HOME/sessions`, so keep it on the isolated home as well.
        .env("GROK_HOME", root.join("home").join(".grok"))
        .env("CLAUDE_CONFIG_DIR", root.join("home").join(".claude"))
        // Pi's private bin directory can otherwise point at a real install.
        .env_remove("PI_CODING_AGENT_DIR")
        // A developer's exported setup token would add a discovered provider.
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .env("CODEX_GATEWAY_CONFIG", root.join("config.json"))
        .env("CODEX_GATEWAY_RUNTIME_FILE", root.join("runtime.json"))
        .env("CODEX_GATEWAY_DAEMON_FILE", root.join("daemon.json"))
        .env("CODEX_GATEWAY_SERVICE_ID", service_id)
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .env("XDG_DATA_HOME", root.join("xdg-data"))
        .env("XDG_STATE_HOME", root.join("xdg-state"))
        .env("XDG_CACHE_HOME", root.join("xdg-cache"))
        .env("APPDATA", root.join("appdata"))
        .env("LOCALAPPDATA", root.join("localappdata"));
    for proxy in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        command.env(proxy, DEAD_PROXY);
    }
    for no_proxy in ["NO_PROXY", "no_proxy"] {
        command.env(no_proxy, "127.0.0.1,localhost");
    }
}

/// Isolated blocking command for the binary.
pub fn cli(root: &Path) -> Command {
    let mut command = Command::new(BINARY);
    isolate(&mut command, root);
    command
}

/// Isolated tokio command for the binary.
pub fn tokio_cli(root: &Path) -> tokio::process::Command {
    tokio_cli_from(root, BINARY)
}

/// Upgrade tests must isolate both versions of the executable identically.
pub fn tokio_cli_from(root: &Path, binary: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(binary);
    isolate(command.as_std_mut(), root);
    command
}

/// Reap the foreground gateway even when an assertion unwinds the test.
/// Tokio's kill_on_drop alone can outlive a runtime that is shutting down.
pub(super) struct Gateway(pub(super) tokio::process::Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
        for _ in 0..100 {
            match self.0.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }
}

pub fn web_search_sse() -> String {
    [
        serde_json::json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"Claude Sonnet 5","stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
        serde_json::json!({"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use","id":"srvtoolu_123","name":"web_search","input":{}}}),
        serde_json::json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"OpenAI Codex\"}"}}),
        serde_json::json!({"type":"content_block_stop","index":1}),
        serde_json::json!({"type":"content_block_start","index":2,"content_block":{"type":"web_search_tool_result","tool_use_id":"srvtoolu_123","content":[{"type":"web_search_result","title":"Codex","url":"https://openai.com/codex"}]}}),
        serde_json::json!({"type":"content_block_stop","index":2}),
        serde_json::json!({"type":"message_stop"}),
    ]
    .into_iter()
    .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
    .collect()
}
