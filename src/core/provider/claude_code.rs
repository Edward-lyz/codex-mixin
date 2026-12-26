//! Claude Code plan allowance and model list. The subscription token cannot
//! call the usage endpoint, so the allowance is the one Anthropic attaches to
//! each reply the official client receives; the latest values are kept for
//! `quota`. The model list comes from the signed-in CLI itself.
use std::io::{BufReader, Read};
use std::time::Duration;

use anyhow::Context;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::{ProviderModel, ProviderRuntime};

/// The subscription CLI manages its own prompt cache, so Mixin never adds
/// `cache_control` breakpoints to the requests it forwards.
#[derive(Debug)]
pub(super) struct ClaudeCodeAdapter;

pub(super) static ADAPTER: ClaudeCodeAdapter = ClaudeCodeAdapter;

impl super::adapter::ProviderAdapter for ClaudeCodeAdapter {
    fn wire_policy_for_model(
        &self,
        def: &super::ProviderDefinition,
        model: &str,
    ) -> super::WirePolicy {
        let mut policy = super::adapter::base_wire_policy(def, model);
        policy.manages_prompt_cache = true;
        policy
    }
}

const FILE: &str = "claude-code-limits";
const WINDOWS: [(&str, &str, &str); 2] = [("5h", "five_hour", "5h"), ("7d", "seven_day", "7d")];
pub(crate) const CLI_NAME: &str = "claude";
/// Variables an enclosing Claude Code session sets for its children; the
/// CLI would otherwise treat itself as nested or reuse the parent's channel.
/// API-key variables would switch it from the subscription to API billing.
pub(crate) const INHERITED_ENV: [&str; 9] = [
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
];
pub(crate) const TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// Only added accounts get a private CLI profile. The default `claude-code`
/// provider keeps the user's own profile, which a token saved by discovery
/// may already rely on. Every named provider belongs to its own account, so
/// clearing its token must not make it fall back to the default login.
pub(crate) fn uses_isolated_profile(provider_id: &str) -> bool {
    provider_id != super::CLAUDE_CODE_PRESET_ID
        || crate::platform::oauth::claude_code_isolated_login_exists(provider_id)
}
/// The SDK handshake answers with the models the account can pick; it sends
/// no model request, so listing costs no allowance.
const INITIALIZE: &[u8] =
    b"{\"type\":\"control_request\",\"request_id\":\"mixin-models\",\"request\":{\"subtype\":\"initialize\"}}\n";
const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// Separates the resolved version from its blurb in the CLI's description,
/// as in "Fable 5.2 \u{b7} Most capable ...".
const DESCRIPTION_SEPARATOR: &str = " \u{b7} ";

/// Models the signed-in `claude` CLI offers through its aliases, resolved to
/// the concrete ids `--model` accepts.
pub(crate) async fn discover_models(
    provider: &ProviderRuntime,
) -> anyhow::Result<Vec<ProviderModel>> {
    let program = crate::platform::agent_cli::find_command(CLI_NAME)
        .context("Claude Code CLI `claude` was not found; install it and sign in")?;
    let workdir = std::env::temp_dir().join("codex-mixin-claude-code");
    crate::platform::ensure_owner_only_dir(&workdir)
        .context("create the Claude Code working directory")?;
    let mut command = crate::platform::launcher_command(&program);
    command
        .args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--setting-sources",
            "",
            "--safe-mode",
            "--no-chrome",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--settings",
            r#"{"disableAllHooks":true}"#,
        ])
        .env_remove("BUN_OPTIONS")
        .env_remove("NODE_OPTIONS")
        .current_dir(&workdir);
    let token = provider.definition().auth.api_key.trim();
    let isolated = uses_isolated_profile(provider.id());
    if isolated
        && token.is_empty()
        && !crate::platform::oauth::claude_code_isolated_login_exists(provider.id())
    {
        anyhow::bail!(
            "Claude Code provider `{}` is not signed in; authorize it before refreshing models",
            provider.id()
        );
    }
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if (text.starts_with("CLAUDE_") || text.starts_with("ANTHROPIC_"))
            && text != "CLAUDE_CONFIG_DIR"
            && text != "CLAUDE_CODE_GIT_BASH_PATH"
            && (text != TOKEN_ENV || isolated || !token.is_empty())
        {
            command.env_remove(name);
        }
    }
    // Set this after removing inherited Claude overrides.
    command.env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
    for name in INHERITED_ENV {
        command.env_remove(name);
    }
    if isolated {
        let profile = crate::platform::oauth::claude_code_account_config_dir(provider.id());
        crate::platform::ensure_owner_only_dir(&profile)
            .context("create the isolated Claude Code account profile")?;
        crate::platform::oauth::ensure_claude_code_onboarding(&profile)
            .context("finish onboarding for the isolated Claude Code account profile")?;
        command.env("CLAUDE_CONFIG_DIR", profile);
    }
    if !token.is_empty() {
        command.env(TOKEN_ENV, token);
    }
    crate::platform::prepare_background_command(&mut command);
    let outcome = tokio::task::spawn_blocking(move || {
        crate::platform::agent_cli::run_command_with_input(
            command,
            MODEL_LIST_TIMEOUT,
            "Claude Code model list",
            Some(INITIALIZE.to_vec()),
        )
    })
    .await
    .context("list Claude Code models")??;
    parse_models(&outcome.stdout)
}

fn parse_models(stdout: &str) -> anyhow::Result<Vec<ProviderModel>> {
    let response = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["type"] == "control_response")
        .context("Claude Code did not answer the model list handshake")?;
    let response = &response["response"];
    if response["subtype"] == "error" {
        anyhow::bail!(
            "Claude Code rejected the model list handshake: {}",
            response["error"].as_str().unwrap_or("unknown error")
        );
    }
    let entries = response["response"]["models"]
        .as_array()
        .context("Claude Code handshake reported no models")?;
    let mut models: Vec<ProviderModel> = Vec::new();
    for entry in entries {
        // Older CLIs report only the alias; keep entries that already name a model.
        let Some(id) = entry["resolvedModel"]
            .as_str()
            .or_else(|| {
                entry["value"]
                    .as_str()
                    .filter(|id| id.starts_with("claude-"))
            })
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if models.iter().any(|model| model.id == id) {
            continue;
        }
        let name = entry["description"]
            .as_str()
            .and_then(|description| description.split(DESCRIPTION_SEPARATOR).next())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map_or_else(|| id.to_owned(), |name| format!("Claude {name}"));
        models.push(super::spec::claude_code_model(id, &name));
    }
    anyhow::ensure!(
        !models.is_empty(),
        "Claude Code handshake listed no usable models"
    );
    Ok(models)
}

/// Remember the allowance headers of one reply; replies without any are ignored.
pub(crate) fn record_limits(provider_id: &str, headers: &Value) -> anyhow::Result<()> {
    let mut windows = serde_json::Map::new();
    for (prefix, key, _) in WINDOWS {
        let number = |suffix: &str| {
            headers
                .get(format!("anthropic-ratelimit-unified-{prefix}-{suffix}"))
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value >= 0.0)
        };
        if let Some(utilization) = number("utilization") {
            windows.insert(
                key.to_owned(),
                json!({"utilization": utilization, "reset": number("reset")}),
            );
        }
    }
    if windows.is_empty() {
        return Ok(());
    }
    let path = limits_path(provider_id);
    // Parallel replies can report different windows. Serialize the read and
    // atomic replacement for this provider only, inside the blocking worker.
    let _lock = crate::platform::oauth::lock_oauth(&path).context("lock Claude Code allowance")?;
    let now = Utc::now();
    if windows.len() < WINDOWS.len()
        && let Err(error) = keep_active_windows(&path, now, &mut windows)
    {
        // A damaged older snapshot must not prevent saving new observations.
        tracing::warn!(%error, "could not retain earlier Claude Code allowance windows");
    }
    let snapshot = json!({"captured_at_ms": now.timestamp_millis(), "windows": windows});
    crate::platform::oauth::save_oauth(&path, &serde_json::to_vec(&snapshot)?)
        .context("save Claude Code allowance")
}

fn read_allowance(file: std::fs::File) -> anyhow::Result<Value> {
    // This file contains only two small allowance windows. Bound the read on
    // the reply path even if an unrelated file occupies the snapshot path.
    serde_json::from_reader(BufReader::new(file.take(16 * 1024)))
        .context("read Claude Code allowance")
}

fn capture_time(snapshot: &Value, window: &Value) -> Option<DateTime<Utc>> {
    window
        .get("captured_at_ms")
        .unwrap_or(&snapshot["captured_at_ms"])
        .as_i64()
        .and_then(DateTime::from_timestamp_millis)
}

fn reset_time(window: &Value) -> Option<DateTime<Utc>> {
    window["reset"]
        .as_f64()
        .filter(|seconds| *seconds > 0.0)
        .and_then(|seconds| DateTime::from_timestamp(seconds as i64, 0))
}

fn keep_active_windows(
    path: &std::path::Path,
    now: DateTime<Utc>,
    windows: &mut serde_json::Map<String, Value>,
) -> anyhow::Result<()> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let previous = read_allowance(file)?;
    for (_, key, _) in WINDOWS {
        if windows.contains_key(key) {
            continue;
        }
        let window = &previous["windows"][key];
        let Some(reset) = reset_time(window).filter(|reset| *reset > now) else {
            continue;
        };
        let Some(captured) = capture_time(&previous, window).filter(|time| *time <= now) else {
            continue;
        };
        let Some(utilization) = window["utilization"].as_f64().filter(|v| *v >= 0.0) else {
            continue;
        };
        // Older snapshots timestamp the whole reply. Freeze that timestamp
        // before replacing it with the time of the partial reply.
        windows.insert(
            key.to_owned(),
            json!({
                "captured_at_ms": captured.timestamp_millis(),
                "utilization": utilization,
                "reset": reset.timestamp()
            }),
        );
    }
    Ok(())
}

/// Allowance snapshot of one Claude Code account; the default instance keeps
/// the original file name.
pub(crate) fn limits_path(provider_id: &str) -> std::path::PathBuf {
    crate::platform::oauth::oauth_path(&if provider_id == "claude-code" {
        FILE.to_owned()
    } else {
        format!("{FILE}-{provider_id}")
    })
}

/// Rows in the shape `quota --json` prints for percentage windows.
pub fn fetch_claude_code_quota(provider_id: &str) -> anyhow::Result<Vec<Value>> {
    let path = limits_path(provider_id);
    let file = std::fs::File::open(&path).map_err(|error| {
        anyhow::anyhow!(
            "no Claude allowance recorded yet; it appears after the first request through Mixin ({error})"
        )
    })?;
    let snapshot = read_allowance(file)?;
    let now = Utc::now();
    let mut rows = Vec::new();
    for (_, key, label) in WINDOWS {
        let Some(window) = snapshot["windows"].get(key) else {
            continue;
        };
        let Some(captured) = capture_time(&snapshot, window) else {
            continue;
        };
        let Some(utilization) = window["utilization"].as_f64().filter(|v| *v >= 0.0) else {
            continue;
        };
        let reset = reset_time(window);
        // A window that reset after the capture has started over.
        let expired = reset.is_some_and(|reset| reset <= now);
        let used = if expired {
            0.0
        } else {
            (utilization * 100.0).clamp(0.0, 100.0)
        };
        let window_seconds: Option<u64> = match key {
            "five_hour" => Some(5 * 3_600),
            "seven_day" => Some(7 * 86_400),
            _ => None,
        };
        rows.push(json!({
            "quota_id": key, "label": label, "currency": null, "unit": "percent",
            "source": "claude_code_headers", "value": used, "used": used, "limit": 100.0,
            "remaining": 100.0 - used,
            "reset_at": reset.filter(|_| !expired).map(|reset| reset.to_rfc3339()),
            "window_seconds": window_seconds,
            "error": null, "stale_at": captured.to_rfc3339(),
        }));
    }
    anyhow::ensure!(
        !rows.is_empty(),
        "Claude Code allowance snapshot has no measured windows with capture times"
    );
    Ok(rows)
}
