use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use crate::error::ErrorReason;
use anyhow::{Context, bail, ensure};
use codex_mixin_platform::oauth as platform;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, watch};

use super::super::claude_code::{CLI_NAME, INHERITED_ENV, TOKEN_ENV};
use super::oauth::open_browser_best_effort;

pub(crate) const OPENED_URL_ENV: &str = "CODEX_MIXIN_OPENED_URL";

pub(crate) fn handle_browser_intercept_if_set() -> Option<i32> {
    let path = std::env::var_os(OPENED_URL_ENV)?;
    let written = std::env::args_os()
        .nth(1)
        .and_then(|arg| arg.into_string().ok())
        .is_some_and(|url| !url.trim().is_empty() && std::fs::write(path, url.trim()).is_ok());
    Some(i32::from(!written))
}

pub(crate) fn validate_setup_token(raw: &str) -> anyhow::Result<String> {
    let raw = raw.trim();
    let value = raw
        .strip_prefix("CLAUDE_CODE_OAUTH_TOKEN=")
        .unwrap_or(raw)
        .trim();
    let token = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
        })
        .unwrap_or(value)
        .trim();
    ensure!(!token.is_empty(), "Claude Code setup token is empty");
    ensure!(
        !token.starts_with("sk-ant-api"),
        "This is an Anthropic API key. A Claude Code setup token (sk-ant-oat...) is required"
    );
    ensure!(
        token.starts_with("sk-ant-oat"),
        "Claude Code setup tokens must start with sk-ant-oat"
    );
    ensure!(
        token.len() <= 512 && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "Claude Code setup tokens must contain at most 512 printable ASCII characters with no whitespace"
    );
    Ok(token.to_owned())
}

pub(crate) async fn login_claude_code<F>(
    provider_id: &str,
    timeout: Duration,
    on_url: F,
) -> anyhow::Result<Value>
where
    F: FnOnce(&str),
{
    let id = provider_id.to_owned();
    let (config_dir, program, capture) =
        tokio::task::spawn_blocking(move || prepare_login(&id)).await??;
    let mut login = claude_command(&program, &config_dir);
    login
        .args(["auth", "login", "--claudeai"])
        .env("BROWSER", std::env::current_exe()?)
        .env(OPENED_URL_ENV, capture.as_os_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    tokio::time::timeout(timeout, async {
        let child = login.spawn().context("start Claude Code login")?;
        let result = monitor_login(child, &capture, on_url).await?;
        ensure_success(&result, "login")?;
        let result = claude_command(&program, &config_dir)
            .args(["auth", "status", "--json"])
            .stdin(Stdio::null())
            .output()
            .await
            .context("read Claude Code account status")?;
        ensure_success(&result, "account status")?;
        let status: Value = serde_json::from_slice(&result.stdout)
            .context("invalid Claude Code account status JSON")?;
        ensure!(
            status["loggedIn"].as_bool() == Some(true),
            ErrorReason::LoginRequired.error("Claude Code account is not signed in")
        );
        Ok(status)
    })
    .await
    .context("Claude Code login timed out")?
}

fn prepare_login(provider_id: &str) -> anyhow::Result<(PathBuf, PathBuf, tempfile::TempPath)> {
    let config_dir = platform::ensure_claude_code_isolated_dir(provider_id)?;
    platform::ensure_claude_code_onboarding(&config_dir)?;
    let program = crate::platform::agent_cli::find_command(CLI_NAME)
        .context("Claude Code CLI `claude` was not found; install it before signing in")?;
    let capture = tempfile::Builder::new()
        .prefix(".opened-url-")
        .tempfile_in(&config_dir)?
        .into_temp_path();
    Ok((config_dir, program, capture))
}

fn claude_command(program: &Path, config_dir: &Path) -> Command {
    let mut command = Command::from(crate::platform::launcher_command(program));
    for name in INHERITED_ENV {
        command.env_remove(name);
    }
    for name in [TOKEN_ENV, OPENED_URL_ENV, "BUN_OPTIONS", "NODE_OPTIONS"] {
        command.env_remove(name);
    }
    command
        .env("CLAUDE_CONFIG_DIR", config_dir)
        .kill_on_drop(true);
    command
}

#[derive(Clone, Debug)]
struct ExpectedCallback {
    host: String,
    port: u16,
    path: String,
}

async fn monitor_login(
    mut child: Child,
    capture: &Path,
    on_url: impl FnOnce(&str),
) -> anyhow::Result<Output> {
    let mut stdin = child
        .stdin
        .take()
        .context("Claude Code login has no input pipe")?;
    let (callback_tx, callback_rx) = watch::channel(None);
    let forward = forward_terminal_input(&mut stdin, callback_rx);
    let wait = child.wait_with_output();
    let mut on_url = Some(on_url);
    let mut poll = tokio::time::interval(Duration::from_millis(100));
    tokio::pin!(wait, forward);
    loop {
        tokio::select! {
            result = &mut wait => {
                if let Some(on_url) = on_url.take() {
                    publish_url(capture, on_url).await?;
                }
                return result.context("wait for Claude Code login");
            }
            result = &mut forward => {
                return result.and_then(|()| bail!("Claude Code terminal input stopped"));
            }
            _ = poll.tick(), if on_url.is_some() => {
                if let Some(url) = capture_url(capture).await? && let Some(on_url) = on_url.take() {
                    let _ = callback_tx.send(expected_callback_from_auth_url(&url));
                    on_url(url.as_str());
                    open_browser_best_effort(url.as_str());
                }
            }
        }
    }
}

async fn publish_url(capture: &Path, on_url: impl FnOnce(&str)) -> anyhow::Result<()> {
    if let Some(url) = capture_url(capture).await? {
        on_url(url.as_str());
        open_browser_best_effort(url.as_str());
    }
    Ok(())
}

fn expected_callback_from_auth_url(auth_url: &url::Url) -> Option<ExpectedCallback> {
    let redirect = auth_url
        .query_pairs()
        .find(|(key, _)| key == "redirect_uri")
        .map(|(_, value)| value)?;
    let parsed = url::Url::parse(&redirect).ok()?;
    let host = match parsed.host_str() {
        Some(host @ ("127.0.0.1" | "localhost")) => host,
        _ => return None,
    };
    if parsed.scheme() != "http" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    Some(ExpectedCallback {
        host: host.to_owned(),
        port: parsed.port()?,
        path: parsed.path().to_owned(),
    })
}

async fn capture_url(capture: &Path) -> anyhow::Result<Option<url::Url>> {
    let raw = tokio::fs::read_to_string(capture)
        .await
        .context("read Claude Code browser URL")?;
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let url = url::Url::parse(raw).context("Claude Code returned an invalid browser URL")?;
    ensure!(
        url.scheme() == "https" && url.has_host(),
        "Claude Code returned a non-HTTPS browser URL"
    );
    Ok(Some(url))
}

async fn forward_terminal_input(
    stdin: &mut ChildStdin,
    expected_callback: watch::Receiver<Option<ExpectedCallback>>,
) -> anyhow::Result<()> {
    if !std::io::stdin().is_terminal() {
        return std::future::pending().await;
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()?;
    let (sender, mut receiver) = mpsc::channel(1);
    // A blocking terminal read must not delay runtime shutdown after a
    // browser callback completes.
    std::thread::Builder::new()
        .name("claude-oauth-paste".to_owned())
        .spawn(move || {
            while !sender.is_closed() {
                let mut line = String::new();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) => break,
                    Err(error) => {
                        tracing::debug!(%error, "Claude Code terminal input failed");
                        break;
                    }
                    Ok(_) => {}
                }
                if sender.blocking_send(line).is_err() {
                    break;
                }
            }
        })
        .context("start the Claude Code terminal reader")?;
    while let Some(line) = receiver.recv().await {
        if let Err(error) = forward_line(stdin, &client, &expected_callback, line.trim()).await {
            tracing::debug!(%error, "Claude Code rejected terminal input");
        }
    }
    std::future::pending().await
}

async fn forward_line(
    stdin: &mut ChildStdin,
    client: &reqwest::Client,
    expected_callback: &watch::Receiver<Option<ExpectedCallback>>,
    line: &str,
) -> anyhow::Result<()> {
    if line.is_empty() {
        return Ok(());
    }
    if line.starts_with("http://127.0.0.1:") || line.starts_with("http://localhost:") {
        let expected = expected_callback
            .borrow()
            .clone()
            .context("Claude Code login does not expect a loopback callback URL")?;
        let url = url::Url::parse(line).context("invalid Claude Code callback URL")?;
        ensure!(
            url.scheme() == "http"
                && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
                && url.username().is_empty()
                && url.password().is_none()
                && url.port() == Some(expected.port)
                && url.path() == expected.path,
            "Claude Code callback URL does not match the active login redirect_uri"
        );
        let mut target = url::Url::parse(&format!(
            "http://{}:{}{}",
            expected.host, expected.port, expected.path
        ))
        .context("build Claude Code loopback callback URL")?;
        target.set_query(url.query());
        let result = client
            .get(target)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        ensure!(
            result.status().is_success(),
            "Claude Code callback returned {}",
            result.status()
        );
        return Ok(());
    }
    stdin.write_all(format!("{line}\n").as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

fn ensure_success(result: &Output, operation: &str) -> anyhow::Result<()> {
    if result.status.success() {
        return Ok(());
    }
    let summary = [&result.stderr, &result.stdout]
        .into_iter()
        .map(|bytes| String::from_utf8_lossy(bytes))
        .find_map(|output| {
            output
                .lines()
                .map(str::trim)
                .find(|line| {
                    let lower = line.to_ascii_lowercase();
                    (lower.contains("error") || lower.contains("failed"))
                        && !lower.contains("http")
                        && !lower.contains("token")
                        && !lower.contains("code=")
                        && !lower.contains("state=")
                })
                .map(|line| line.chars().take(300).collect::<String>())
        });
    bail!(
        "Claude Code {operation} failed ({}): {}",
        result.status,
        summary.as_deref().unwrap_or("no diagnostic output")
    );
}
