//! Claude Code plan allowance and model list. The subscription token cannot
//! call the usage endpoint, so the allowance is the one Anthropic attaches to
//! each reply the official client receives; the latest values are kept for
//! `quota`. The model list comes from the signed-in CLI itself.
use std::io::{BufReader, Read};
use std::time::Duration;

use crate::error::ErrorReason;
use anyhow::Context;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::local_oauth::claude_allowance_owner;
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
        anyhow::bail!(ErrorReason::LoginRequired.error(format!(
            "Claude Code provider `{}` is not signed in; authorize it before refreshing models",
            provider.id()
        )));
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

/// One writer per CLI session. Coalesce pending measurements into at most
/// two windows, without making token delivery wait for a lock or a disk sync.
/// The writer drains the last update and exits when the forwarder drops.
pub(crate) fn allowance_recorder(
    provider_id: String,
    owner: Option<String>,
) -> (impl Fn(&Value), impl Future<Output = ()>) {
    let path = limits_path(&provider_id);
    let (updates, mut pending) = tokio::sync::watch::channel(Value::Null);
    let record = move |headers: &Value| {
        let Some(owner) = owner.as_deref() else {
            return;
        };
        let now = Utc::now();
        let windows = measured_windows(headers);
        if windows.is_empty() {
            return;
        }
        let mut snapshot = json!({
            "owner": owner, "captured_at_ms": now.timestamp_millis(), "windows": windows
        });
        updates.send_modify(|last| {
            keep_active_windows(&mut snapshot, last, now);
            *last = snapshot;
        });
    };
    let writer = async move {
        while pending.changed().await.is_ok() {
            let snapshot = pending.borrow_and_update().clone();
            let path = path.clone();
            let result = tokio::task::spawn_blocking(move || save_allowance(&path, snapshot)).await;
            if let Err(error) = result
                .map_err(anyhow::Error::from)
                .and_then(|result| result)
            {
                tracing::warn!(%error, "could not record the Claude Code allowance");
            }
        }
    };
    (record, writer)
}

fn measured_windows(headers: &Value) -> serde_json::Map<String, Value> {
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
    windows
}

fn allowance_lock(path: &std::path::Path) -> anyhow::Result<std::fs::File> {
    use std::fs::{OpenOptions, TryLockError};
    use std::time::Instant;
    crate::platform::ensure_owner_only_dir(path.parent().context("missing allowance directory")?)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    crate::platform::set_owner_only_mode_on(&file)?;
    // A busy cache must not keep a cancelled session alive for an OAuth
    // refresh timeout. Allow a short overlap with another session's rename.
    let deadline = Instant::now() + Duration::from_millis(100);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error).context("lock Claude Code allowance"),
        }
    }
}

fn save_allowance(path: &std::path::Path, mut snapshot: Value) -> anyhow::Result<()> {
    let _lock = allowance_lock(path)?;
    let now = Utc::now();
    match std::fs::File::open(path) {
        Ok(file) => match read_allowance(file) {
            Ok(mut previous) => {
                // A different worker can save a later reply first.
                if previous["windows"].is_object()
                    && previous["captured_at_ms"].as_i64().is_some_and(|time| {
                        time <= now.timestamp_millis()
                            && Some(time) > snapshot["captured_at_ms"].as_i64()
                    })
                {
                    std::mem::swap(&mut previous, &mut snapshot);
                }
                keep_active_windows(&mut snapshot, &previous, now);
            }
            Err(error) => tracing::warn!(%error, "could not read earlier Claude Code allowance"),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    crate::platform::oauth::save_oauth(path, &serde_json::to_vec(&snapshot)?)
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

fn keep_active_windows(snapshot: &mut Value, previous: &Value, now: DateTime<Utc>) {
    if snapshot["owner"].as_str().is_none() || snapshot["owner"] != previous["owner"] {
        return;
    }
    for (_, key, _) in WINDOWS {
        let window = &previous["windows"][key];
        let Some(reset) = reset_time(window).filter(|reset| *reset > now) else {
            continue;
        };
        let Some(captured) = capture_time(previous, window).filter(|time| *time <= now) else {
            continue;
        };
        if let Some(current) = snapshot["windows"].get(key)
            && capture_time(snapshot, current).is_some_and(|time| time >= captured)
        {
            continue;
        }
        let Some(utilization) = window["utilization"].as_f64().filter(|v| *v >= 0.0) else {
            continue;
        };
        // Keep the original observation time when a partial reply is newer.
        snapshot["windows"][key] = json!({
            "captured_at_ms": captured.timestamp_millis(),
            "utilization": utilization,
            "reset": reset.timestamp()
        });
    }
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

fn allowance_snapshot(provider_id: &str, token: &str) -> anyhow::Result<Value> {
    let path = limits_path(provider_id);
    let file = std::fs::File::open(&path).map_err(|error| {
        anyhow::anyhow!(
            "no Claude allowance recorded yet; it appears after the first request through Mixin ({error})"
        )
    })?;
    let snapshot = read_allowance(file)?;
    let profile = uses_isolated_profile(provider_id)
        .then(|| crate::platform::oauth::claude_code_account_config_dir(provider_id));
    let owner = claude_allowance_owner(profile.as_deref(), token)
        .context("cannot identify the current Claude Code account for its allowance")?;
    anyhow::ensure!(
        snapshot["owner"].as_str() == Some(owner.as_str()),
        "no allowance recorded for the current Claude Code account yet"
    );
    Ok(snapshot)
}

struct Allowance {
    used: f64,
    captured: DateTime<Utc>,
    reset: Option<DateTime<Utc>>,
}

fn active_window(snapshot: &Value, key: &str, now: DateTime<Utc>) -> Option<Allowance> {
    let window = snapshot["windows"].get(key)?;
    let captured = capture_time(snapshot, window).filter(|time| *time <= now)?;
    let utilization = window["utilization"].as_f64().filter(|v| *v >= 0.0)?;
    let reset = reset_time(window);
    // The old period ended. No measurement exists for the next one yet.
    if reset.is_some_and(|reset| reset <= now) {
        return None;
    }
    Some(Allowance {
        used: (utilization * 100.0).clamp(0.0, 100.0),
        captured,
        reset,
    })
}

pub(crate) fn quota_reserved(provider_id: &str, token: &str, freshness: Duration) -> bool {
    let Ok(snapshot) = allowance_snapshot(provider_id, token) else {
        return false;
    };
    let now = Utc::now();
    WINDOWS.iter().any(|(_, key, _)| {
        active_window(&snapshot, key, now).is_some_and(|window| {
            // Do not pin an account indefinitely on a reply lacking a reset.
            100.0 - window.used <= super::SUBSCRIPTION_RESERVE_PERCENT
                && (window.reset.is_some() || window.captured + freshness > now)
        })
    })
}

/// Rows in the shape `quota --json` prints for percentage windows.
pub fn fetch_claude_code_quota(provider: &ProviderRuntime) -> anyhow::Result<Vec<Value>> {
    let snapshot = allowance_snapshot(provider.id(), &provider.definition().auth.api_key)?;
    let now = Utc::now();
    let mut rows = Vec::new();
    for (_, key, label) in WINDOWS {
        let Some(Allowance {
            used,
            captured,
            reset,
        }) = active_window(&snapshot, key, now)
        else {
            continue;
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
            "reset_at": reset.map(|reset| reset.to_rfc3339()),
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
