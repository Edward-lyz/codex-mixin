use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use axum::http::HeaderMap;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use toml_edit::{DocumentMut, InlineTable, Item, Table, Value as TomlValue, value as toml_value};

use crate::config::{GatewayConfig, LEGACY_FUSION_MODEL_PREFIX, OFFICIAL_MODEL_PREFIX};
use crate::gateway::GatewayExecutor;
use crate::gateway_access::{CODEX_CLIENT_KEY_HEADER, GatewayClient};

use super::analysis::normalize_panel_analysis;

pub(super) const MAX_CONCURRENT_HEADLESS_PANELS: usize = 4;
const MAX_STREAM_CAPTURE_BYTES: usize = 1024 * 1024;
const POST_EXIT_PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const CODEX_FUSION_KEY_ENV: &str = "CODEX_MIXIN_FUSION_API_KEY";
const STRIPPED_AMBIENT_ENV_VARS: [&str; 20] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_API_KEY",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HeadlessCliKind {
    Codex,
    Claude,
    OpenCode,
    Pi,
}

impl HeadlessCliKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::OpenCode => "opencode",
            Self::Pi => "pi",
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct HeadlessCli {
    pub(super) kind: HeadlessCliKind,
    pub(super) program: PathBuf,
}

#[derive(Clone, Debug)]
pub(super) struct LoopbackTarget {
    pub(super) base_url: String,
    pub(super) api_key: String,
    pub(super) codex_client_key: Option<String>,
    pub(super) no_proxy: String,
}

struct ProcessTreeGuard {
    pid: Option<u32>,
}

impl ProcessTreeGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pid }
    }

    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            let _ = std::thread::Builder::new()
                .name("fusion-kill-tree".to_owned())
                .spawn(move || {
                    let _ = crate::platform::kill_process_tree(pid);
                });
        }
    }
}

pub(super) fn detect_available_clis(headers: &HeaderMap) -> Vec<HeadlessCli> {
    let mut order = Vec::with_capacity(4);
    if let Some(preferred) = preferred_cli_from_headers(headers) {
        order.push(preferred);
    }
    for kind in [
        HeadlessCliKind::Codex,
        HeadlessCliKind::Claude,
        HeadlessCliKind::OpenCode,
        HeadlessCliKind::Pi,
    ] {
        if !order.contains(&kind) {
            order.push(kind);
        }
    }
    order
        .into_iter()
        .filter_map(|kind| find_cli_program(kind).map(|program| HeadlessCli { kind, program }))
        .collect()
}

fn preferred_cli_from_headers(headers: &HeaderMap) -> Option<HeadlessCliKind> {
    if headers.contains_key("anthropic-version") || headers.contains_key("anthropic-beta") {
        return Some(HeadlessCliKind::Claude);
    }
    for name in ["originator", "user-agent"] {
        let Some(value) = headers
            .get(name)
            .and_then(|raw| raw.to_str().ok())
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        if value.contains("claude") {
            return Some(HeadlessCliKind::Claude);
        }
        if value.contains("opencode") {
            return Some(HeadlessCliKind::OpenCode);
        }
        if value.contains("pi-coding-agent") || value.starts_with("pi/") {
            return Some(HeadlessCliKind::Pi);
        }
        if value.contains("codex") {
            return Some(HeadlessCliKind::Codex);
        }
    }
    None
}

fn find_cli_program(kind: HeadlessCliKind) -> Option<PathBuf> {
    match kind {
        HeadlessCliKind::Codex => crate::platform::agent_cli::find_command("codex").or_else(|| {
            crate::platform::codex_cli_candidates()
                .into_iter()
                .find(|path| path.is_file())
        }),
        HeadlessCliKind::Claude => crate::platform::agent_cli::find_command("claude"),
        HeadlessCliKind::OpenCode => crate::platform::agent_cli::find_command("opencode"),
        HeadlessCliKind::Pi => crate::platform::agent_cli::find_command("pi"),
    }
}

pub(super) fn resolve_loopback_target(config: &GatewayConfig) -> Option<LoopbackTarget> {
    if config.bind.port() == 0 {
        return None;
    }
    let addr = crate::config::client_address(config.bind);
    let base_url = format!("http://{addr}");
    let no_proxy = format!("127.0.0.1,localhost,::1,{}", addr.ip());
    let bearer_client_key = [
        GatewayClient::Claude,
        GatewayClient::OpenCode,
        GatewayClient::Pi,
        GatewayClient::Dsh,
        GatewayClient::ClaudeDesktop,
    ]
    .into_iter()
    .filter_map(|client| config.gateway_client_keys.get(client))
    .chain(
        config
            .gateway_client_keys
            .frameworks
            .values()
            .filter_map(Option::as_deref),
    )
    .map(str::trim)
    .find(|key| !key.is_empty());
    let codex_client_key = if bearer_client_key.is_none() {
        config
            .gateway_client_keys
            .get(GatewayClient::Codex)
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
    } else {
        None
    };
    let api_key = bearer_client_key
        .or_else(|| {
            config
                .gateway_api_key
                .as_deref()
                .map(str::trim)
                .filter(|key| !key.is_empty())
        })
        .or_else(|| {
            config
                .gateway_api_keys
                .iter()
                .map(|entry| entry.key.trim())
                .find(|key| !key.is_empty())
        })
        .unwrap_or("codex-mixin-fusion")
        .to_owned();
    Some(LoopbackTarget {
        base_url,
        api_key,
        codex_client_key,
        no_proxy,
    })
}

pub(super) fn cli_model_for_panel(
    executor: &GatewayExecutor,
    model_reference: &str,
) -> Option<String> {
    let trimmed = model_reference.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    if is_fusion_model(executor, trimmed) {
        return None;
    }
    if let Some(bare) = trimmed.strip_prefix(OFFICIAL_MODEL_PREFIX) {
        if bare.is_empty() || is_fusion_model(executor, bare) {
            return None;
        }
        let shadowed_by_failover = executor
            .config
            .failover_routes
            .iter()
            .any(|route| route.entry_model().eq_ignore_ascii_case(bare));
        if executor.providers.resolve_known(bare).is_some() || shadowed_by_failover {
            return None;
        }
        return Some(bare.to_owned());
    }
    Some(trimmed.to_owned())
}

fn is_fusion_model(executor: &GatewayExecutor, candidate: &str) -> bool {
    executor.config.fusion_profiles.iter().any(|profile| {
        profile.model_slug().eq_ignore_ascii_case(candidate)
            || format!("{LEGACY_FUSION_MODEL_PREFIX}{}", profile.id).eq_ignore_ascii_case(candidate)
    })
}

pub(super) async fn run_headless_panel(
    cli: &HeadlessCli,
    target: &LoopbackTarget,
    cwd: &Path,
    model: &str,
    prompt: &str,
) -> Result<String, String> {
    let temp_dir = tempfile::Builder::new()
        .prefix("codex-mixin-fusion-")
        .tempdir()
        .map_err(|err| format!("failed to create headless CLI workspace: {err}"))?;
    let mut command = crate::platform::tokio_launcher_command(&cli.program);
    crate::platform::prepare_background_tokio_command(&mut command);
    crate::platform::isolate_tokio_process_group(&mut command);
    for var in STRIPPED_AMBIENT_ENV_VARS {
        command.env_remove(var);
    }
    command
        .env("NO_PROXY", &target.no_proxy)
        .env("no_proxy", &target.no_proxy)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let codex_output_file = match cli.kind {
        HeadlessCliKind::Codex => Some(configure_codex_command(
            &mut command,
            temp_dir.path(),
            target,
            cwd,
            model,
        )?),
        HeadlessCliKind::Claude => {
            configure_claude_command(&mut command, temp_dir.path(), target, cwd, model);
            None
        }
        HeadlessCliKind::OpenCode => {
            configure_opencode_command(&mut command, temp_dir.path(), target, cwd, model)?;
            None
        }
        HeadlessCliKind::Pi => {
            configure_pi_command(&mut command, temp_dir.path(), target, cwd, model)?;
            None
        }
    };

    let mut child = command
        .spawn()
        .map_err(|err| format!("failed to launch {} headless CLI: {err}", cli.kind.label()))?;
    let mut guard = ProcessTreeGuard::new(child.id());
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let prompt_bytes = prompt.as_bytes();

    let stdout_task = tokio::spawn(read_capped(stdout));
    let stderr_task = tokio::spawn(read_capped(stderr));
    let (_, wait_result) = tokio::join!(
        async move {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(prompt_bytes).await;
                let _ = stdin.shutdown().await;
            }
        },
        child.wait(),
    );

    let status = wait_result
        .map_err(|err| format!("failed to wait on {} headless CLI: {err}", cli.kind.label()))?;
    guard.disarm();

    let stdout_bytes = drain_pipe_task(stdout_task).await;
    let stderr_bytes = drain_pipe_task(stderr_task).await;

    let stdout_text = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes).into_owned();
    if !status.success() {
        let detail = compact_failure_detail(
            &stderr_text,
            &stdout_text,
            &target.api_key,
            target.codex_client_key.as_deref(),
        );
        return Err(format!(
            "{} exited with {}{}",
            cli.kind.label(),
            status,
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        ));
    }

    let raw_output = match cli.kind {
        HeadlessCliKind::Codex => {
            let file_text = match codex_output_file.as_deref() {
                Some(path) => tokio::fs::read_to_string(path).await.unwrap_or_default(),
                None => String::new(),
            };
            if !file_text.trim().is_empty() {
                file_text
            } else {
                strip_ansi(&stdout_text)
            }
        }
        HeadlessCliKind::OpenCode => match extract_opencode_output(&stdout_text) {
            OpenCodeOutput::Extracted(text) => text,
            OpenCodeOutput::EmptyJsonl => {
                return Err("opencode returned no text events".to_owned());
            }
            OpenCodeOutput::Plain => strip_ansi(&stdout_text),
        },
        HeadlessCliKind::Claude | HeadlessCliKind::Pi => strip_ansi(&stdout_text),
    };
    normalize_panel_analysis(&raw_output).map_err(|error| format!("{} {error}", cli.kind.label()))
}

pub(super) fn should_try_secondary_cli(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("failed to launch")
        || lower.contains("unknown option")
        || lower.contains("unrecognized")
        || lower.contains("unknown flag")
        || lower.contains("unexpected argument")
        || lower.contains("usage:")
        || lower.contains("returned no text events")
}

fn configure_codex_command(
    command: &mut tokio::process::Command,
    temp_dir: &Path,
    target: &LoopbackTarget,
    cwd: &Path,
    model: &str,
) -> Result<PathBuf, String> {
    let mut doc = DocumentMut::new();
    doc["model_provider"] = toml_value("codex_mixin");
    doc["model"] = toml_value(model);
    let mut provider = Table::new();
    provider["name"] = toml_value("Codex Mixin");
    provider["base_url"] = toml_value(format!("{}/v1", target.base_url));
    provider["env_key"] = toml_value(CODEX_FUSION_KEY_ENV);
    provider["wire_api"] = toml_value("responses");
    if let Some(client_key) = target.codex_client_key.as_deref() {
        let mut headers = InlineTable::new();
        headers.insert(CODEX_CLIENT_KEY_HEADER, TomlValue::from(client_key));
        provider["http_headers"] = Item::Value(TomlValue::InlineTable(headers));
    }
    let mut providers = Table::new();
    providers["codex_mixin"] = toml_edit::Item::Table(provider);
    doc["model_providers"] = toml_edit::Item::Table(providers);
    let toml_text = doc.to_string();
    crate::platform::write_owner_only(&temp_dir.join("config.toml"), toml_text.as_bytes())
        .map_err(|err| format!("failed to write codex config: {err}"))?;
    let output_file = temp_dir.join("panel-output.md");
    command
        .env("CODEX_HOME", temp_dir)
        .env(CODEX_FUSION_KEY_ENV, &target.api_key)
        .arg("exec")
        .arg("-s")
        .arg("read-only")
        .arg("-C")
        .arg(cwd)
        .arg("--ephemeral")
        .arg("--skip-git-repo-check")
        .arg("--ignore-rules")
        .arg("--color")
        .arg("never")
        .arg("-o")
        .arg(&output_file)
        .arg("-");
    Ok(output_file)
}

fn configure_claude_command(
    command: &mut tokio::process::Command,
    temp_dir: &Path,
    target: &LoopbackTarget,
    cwd: &Path,
    model: &str,
) {
    command
        .current_dir(cwd)
        .env("CLAUDE_CONFIG_DIR", temp_dir)
        .env("ANTHROPIC_BASE_URL", &target.base_url)
        .env("ANTHROPIC_API_KEY", &target.api_key)
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("CLAUDE_CODE_DISABLE_UNKNOWN_MODEL_WINDOW_ENFORCEMENT", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .arg("-p")
        .arg("--bare")
        .arg("--restricted")
        .arg("--model")
        .arg(model)
        .arg("--permission-mode")
        .arg("plan")
        .arg("--permission-prompts")
        .arg("none")
        .arg("--tools")
        .arg("Read,Glob,Grep")
        .arg("--strict-mcp-config")
        .arg("--no-session-persistence")
        .arg("--output-format")
        .arg("text");
    if let Some(client_key) = target.codex_client_key.as_deref() {
        command.env(
            "ANTHROPIC_CUSTOM_HEADERS",
            format!("{CODEX_CLIENT_KEY_HEADER}: {client_key}"),
        );
    }
}

fn configure_opencode_command(
    command: &mut tokio::process::Command,
    temp_dir: &Path,
    target: &LoopbackTarget,
    cwd: &Path,
    model: &str,
) -> Result<(), String> {
    let mut models = serde_json::Map::new();
    models.insert(model.to_owned(), json!({ "name": model }));
    let mut options = json!({
        "baseURL": format!("{}/v1", target.base_url),
        "apiKey": target.api_key
    });
    if let Some(client_key) = target.codex_client_key.as_deref() {
        options["headers"] = json!({
            CODEX_CLIENT_KEY_HEADER: client_key
        });
    }
    let config = json!({
        "$schema": "https://opencode.ai/config.json",
        "permission": {
            "*": "deny",
            "read": "allow",
            "glob": "allow",
            "grep": "allow",
            "list": "allow"
        },
        "provider": {
            "codex-mixin": {
                "npm": "@ai-sdk/openai",
                "name": "Codex Mixin",
                "options": options,
                "models": models
            }
        }
    });
    let config_path = temp_dir.join("opencode.json");
    let bytes = serde_json::to_vec(&config)
        .map_err(|err| format!("failed to render opencode config: {err}"))?;
    crate::platform::write_owner_only(&config_path, &bytes)
        .map_err(|err| format!("failed to write opencode config: {err}"))?;
    command
        .current_dir(cwd)
        .env("OPENCODE_CONFIG", &config_path)
        .env_remove("OPENCODE_CONFIG_CONTENT")
        .env("XDG_CONFIG_HOME", temp_dir.join("xdg-config"))
        .env("XDG_DATA_HOME", temp_dir.join("xdg-data"))
        .env("XDG_STATE_HOME", temp_dir.join("xdg-state"))
        .env("XDG_CACHE_HOME", temp_dir.join("xdg-cache"))
        .arg("run")
        .arg("--standalone")
        .arg("--archived")
        .arg("--agent")
        .arg("plan")
        .arg("--format")
        .arg("json")
        .arg("-m")
        .arg(format!("codex-mixin/{model}"));
    Ok(())
}

fn configure_pi_command(
    command: &mut tokio::process::Command,
    temp_dir: &Path,
    target: &LoopbackTarget,
    cwd: &Path,
    model: &str,
) -> Result<(), String> {
    let mut provider = json!({
        "baseUrl": format!("{}/v1", target.base_url),
        "api": "openai-responses",
        "apiKey": target.api_key,
        "models": [{ "id": model, "name": model }]
    });
    if let Some(client_key) = target.codex_client_key.as_deref() {
        provider["headers"] = json!({
            CODEX_CLIENT_KEY_HEADER: client_key
        });
    }
    let config = json!({
        "providers": {
            "codex-mixin": provider
        }
    });
    let bytes =
        serde_json::to_vec(&config).map_err(|err| format!("failed to render pi config: {err}"))?;
    crate::platform::write_owner_only(&temp_dir.join("models.json"), &bytes)
        .map_err(|err| format!("failed to write pi config: {err}"))?;
    command
        .current_dir(cwd)
        .env("PI_OFFLINE", "1")
        .arg("-p")
        .arg("--no-session")
        .arg("--no-extensions")
        .arg("--no-mcp")
        .arg("--no-skills")
        .arg("--no-prompt-templates")
        .arg("--no-themes")
        .arg("--no-context-files")
        .arg("--no-approve")
        .arg("--offline")
        .arg("--tools")
        .arg("read,grep,find,ls")
        .arg("--agent-dir")
        .arg(temp_dir)
        .arg("--provider")
        .arg("codex-mixin")
        .arg("--model")
        .arg(model);
    Ok(())
}

async fn drain_pipe_task(mut handle: tokio::task::JoinHandle<Vec<u8>>) -> Vec<u8> {
    match tokio::time::timeout(POST_EXIT_PIPE_DRAIN_TIMEOUT, &mut handle).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => Vec::new(),
        Err(_) => {
            handle.abort();
            Vec::new()
        }
    }
}

async fn read_capped<R: AsyncRead + Unpin>(stream: Option<R>) -> Vec<u8> {
    let Some(mut reader) = stream else {
        return Vec::new();
    };
    let mut collected = Vec::new();
    let mut buf = [0_u8; 8192];
    loop {
        let read = match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        if collected.len() < MAX_STREAM_CAPTURE_BYTES {
            let remaining = MAX_STREAM_CAPTURE_BYTES - collected.len();
            collected.extend_from_slice(&buf[..read.min(remaining)]);
        }
    }
    collected
}

#[derive(Debug, Eq, PartialEq)]
enum OpenCodeOutput {
    Extracted(String),
    EmptyJsonl,
    Plain,
}

fn extract_opencode_output(stdout: &str) -> OpenCodeOutput {
    let mut chunks = Vec::new();
    let mut saw_jsonl_event = false;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str).is_some() {
            saw_jsonl_event = true;
        }
        if value.get("type").and_then(Value::as_str) == Some("text")
            && let Some(text) = value
                .get("part")
                .and_then(|part| part.get("text"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        {
            chunks.push(text.to_owned());
        }
    }
    if !chunks.is_empty() {
        OpenCodeOutput::Extracted(chunks.join("\n\n"))
    } else if saw_jsonl_event {
        OpenCodeOutput::EmptyJsonl
    } else {
        OpenCodeOutput::Plain
    }
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn compact_failure_detail(
    stderr: &str,
    stdout: &str,
    secret: &str,
    secondary_secret: Option<&str>,
) -> String {
    let source = if !stderr.trim().is_empty() {
        stderr
    } else {
        stdout
    };
    let cleaned = strip_ansi(source);
    let mut redacted = if secret.is_empty() {
        cleaned
    } else {
        cleaned.replace(secret, "[REDACTED]")
    };
    if let Some(extra) = secondary_secret.filter(|value| !value.is_empty()) {
        redacted = redacted.replace(extra, "[REDACTED]");
    }
    let compact = redacted
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" | ");
    compact.chars().take(240).collect()
}
