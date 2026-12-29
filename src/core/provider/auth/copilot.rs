use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::error::ErrorReason;
use anyhow::{Context, bail, ensure};
use codex_mixin_platform::oauth as platform;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::oauth::open_browser_best_effort;

const CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
const DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
const ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const SESSION_TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";
const DEFAULT_API_BASE: &str = "https://api.githubcopilot.com";
const EDITOR_VERSION: &str = "vscode/1.140.0";
const EDITOR_PLUGIN_VERSION: &str = "copilot-chat/0.68.0";
const INTEGRATION_ID: &str = "vscode-chat";
const USER_AGENT_VALUE: &str = "GitHubCopilotChat/0.68.0";
pub(crate) const API_VERSION_CHAT: &str = "2026-01-09";
pub(crate) const API_VERSION_MODELS: &str = "2026-08-01";
const SESSION_REFRESH_WINDOW_SECONDS: i64 = 120;

pub(crate) fn discover_local_copilot_token() -> Option<(PathBuf, String)> {
    platform::copilot_local_token_paths()
        .into_iter()
        .find_map(|path| {
            let document = read_local(&path)?;
            Some((path, editor_oauth_token(&document)?.to_owned()))
        })
}

pub(crate) fn local_oauth_ready(path: &Path) -> bool {
    read_local(path).as_ref().and_then(oauth_token).is_some()
}

fn read_local(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn field<'a>(document: &'a Value, name: &str) -> Option<&'a str> {
    document[name]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn editor_oauth_token(document: &Value) -> Option<&str> {
    document
        .as_object()?
        .iter()
        .filter(|(host, _)| host.starts_with("github.com"))
        .find_map(|(_, entry)| field(entry, "oauth_token"))
}

fn oauth_token(document: &Value) -> Option<&str> {
    field(document, "oauth_token").or_else(|| editor_oauth_token(document))
}

#[derive(Deserialize)]
struct DeviceAuthorization {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    #[serde(default = "default_poll_interval")]
    interval: u64,
}

fn default_poll_interval() -> u64 {
    5
}

pub(crate) async fn login_copilot_device<F>(
    timeout: Duration,
    on_prompt: F,
) -> anyhow::Result<Value>
where
    F: FnOnce(&str, &str),
{
    let client = crate::platform::proxy::auto_proxy(reqwest::Client::builder())
        .timeout(Duration::from_secs(20))
        .build()?;
    let deadline = Instant::now()
        .checked_add(timeout)
        .context("invalid Copilot sign-in timeout")?;
    tokio::time::timeout_at(deadline, async {
        let authorization: DeviceAuthorization = client
            .post(DEVICE_CODE_URL)
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, USER_AGENT_VALUE)
            .form(&[("client_id", CLIENT_ID), ("scope", "read:user")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let verification = url::Url::parse(&authorization.verification_uri)?;
        ensure!(
            verification.origin() == url::Url::parse("https://github.com")?.origin()
                && verification.username().is_empty()
                && verification.password().is_none(),
            "GitHub returned an invalid device verification URL"
        );
        on_prompt(verification.as_str(), &authorization.user_code);
        open_browser_best_effort(verification.as_str());
        let expires = Instant::now()
            .checked_add(Duration::from_secs(authorization.expires_in))
            .context("invalid Copilot device code expiry")?;
        let token = tokio::time::timeout_at(expires, poll_access_token(&client, &authorization))
            .await
            .context("Copilot device code expired; start sign-in again")??;
        let session = exchange_session(&client, &token).await?;
        Ok(json!({
            "oauth_token": token,
            "api_base": session.session.api_base,
            "updated_at": chrono::Utc::now().to_rfc3339(),
        }))
    })
    .await
    .context("Copilot device sign-in timed out")?
}

async fn poll_access_token(
    client: &reqwest::Client,
    authorization: &DeviceAuthorization,
) -> anyhow::Result<String> {
    let mut interval = authorization.interval.max(1);
    loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let response = client
            .post(ACCESS_TOKEN_URL)
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, USER_AGENT_VALUE)
            .form(&[
                ("client_id", CLIENT_ID),
                ("device_code", &authorization.device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .send()
            .await?;
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .context("invalid GitHub device authorization response")?;
        match field(&body, "error") {
            Some("authorization_pending") => continue,
            Some("slow_down") => interval = interval.saturating_add(5),
            Some("expired_token") => bail!("Copilot device code expired; start sign-in again"),
            Some("access_denied") => bail!("GitHub device authorization was denied"),
            Some(_) => bail!("GitHub device authorization failed ({status})"),
            None => {
                ensure!(
                    status.is_success(),
                    "GitHub device authorization endpoint returned {status}"
                );
                return field(&body, "access_token")
                    .map(str::to_owned)
                    .context("GitHub device authorization returned no access token");
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct CopilotSession {
    pub token: String,
    pub api_base: String,
}

struct ExpiringSession {
    session: CopilotSession,
    expires_at: i64,
}

fn validated_api_base(base: &str) -> anyhow::Result<String> {
    let url = url::Url::parse(base).context("invalid Copilot API URL")?;
    let valid_host = url
        .host_str()
        .is_some_and(|host| host == "githubcopilot.com" || host.ends_with(".githubcopilot.com"));
    ensure!(
        valid_host
            && url.scheme() == "https"
            && url.port_or_known_default() == Some(443)
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "GitHub returned an untrusted Copilot API URL"
    );
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

async fn exchange_session(
    client: &reqwest::Client,
    oauth_token: &str,
) -> anyhow::Result<ExpiringSession> {
    let mut headers = editor_headers();
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(AUTHORIZATION, authorization("token", oauth_token)?);
    let response = client
        .get(SESSION_TOKEN_URL)
        .headers(headers)
        .timeout(Duration::from_secs(20))
        .send()
        .await?;
    let status = response.status();
    match status {
        reqwest::StatusCode::UNAUTHORIZED => {
            bail!(
                ErrorReason::LoginRequired
                    .error("GitHub credentials expired; re-authorize Copilot")
            )
        }
        reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::NOT_FOUND => {
            bail!(ErrorReason::AccessDenied.error(format!(
                "GitHub account does not have access to Copilot ({status})"
            )));
        }
        _ => {}
    }
    ensure!(
        status.is_success(),
        "GitHub Copilot session endpoint returned {status}"
    );
    let body: Value = response
        .json()
        .await
        .context("invalid GitHub Copilot session response")?;
    let session = CopilotSession {
        token: field(&body, "token")
            .context("GitHub Copilot response returned no session token")?
            .to_owned(),
        api_base: validated_api_base(field(&body["endpoints"], "api").unwrap_or(DEFAULT_API_BASE))?,
    };
    let expires_at = body["expires_at"]
        .as_i64()
        .filter(|expires_at| *expires_at > chrono::Utc::now().timestamp())
        .context("GitHub Copilot returned an expired session or no expiry")?;
    Ok(ExpiringSession {
        session,
        expires_at,
    })
}

fn editor_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("editor-version", EDITOR_VERSION),
        ("editor-plugin-version", EDITOR_PLUGIN_VERSION),
        ("copilot-integration-id", INTEGRATION_ID),
        ("user-agent", USER_AGENT_VALUE),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers
}

fn authorization(scheme: &str, token: &str) -> anyhow::Result<HeaderValue> {
    let mut value = HeaderValue::from_str(&format!("{scheme} {token}"))?;
    value.set_sensitive(true);
    Ok(value)
}

struct CachedSession {
    version: (SystemTime, u64),
    token: ExpiringSession,
}

type PerPathSession = Arc<tokio::sync::Mutex<Option<CachedSession>>>;

pub(crate) struct CopilotAuthStore {
    sessions: Mutex<HashMap<PathBuf, PerPathSession>>,
}

impl CopilotAuthStore {
    pub(crate) fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn session(
        &self,
        path: &Path,
        client: &reqwest::Client,
    ) -> anyhow::Result<CopilotSession> {
        let entry = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(path.to_owned())
            .or_default()
            .clone();
        let mut entry = entry.lock().await;
        let metadata = tokio::fs::metadata(path)
            .await
            .context("read Copilot OAuth credential metadata")?;
        let version = (metadata.modified()?, metadata.len());
        if let Some(cached) = entry.as_ref().filter(|cached| {
            cached.version == version
                && cached.token.expires_at
                    > chrono::Utc::now().timestamp() + SESSION_REFRESH_WINDOW_SECONDS
        }) {
            return Ok(cached.token.session.clone());
        }
        let bytes = tokio::fs::read(path)
            .await
            .context("read Copilot OAuth credentials")?;
        let document =
            serde_json::from_slice(&bytes).context("invalid Copilot OAuth credentials")?;
        let oauth_token = oauth_token(&document).ok_or_else(|| {
            ErrorReason::LoginRequired
                .error("GitHub OAuth access token not found; sign in to Copilot")
        })?;
        let token = exchange_session(client, oauth_token).await?;
        let session = token.session.clone();
        *entry = Some(CachedSession { version, token });
        Ok(session)
    }

    pub(crate) fn build_request_headers(
        token: &str,
        api_version: &str,
        is_agent: bool,
        has_vision: bool,
    ) -> anyhow::Result<HeaderMap> {
        let mut headers = editor_headers();
        headers.insert(AUTHORIZATION, authorization("Bearer", token)?);
        headers.insert("x-github-api-version", HeaderValue::from_str(api_version)?);
        headers.insert(
            "openai-intent",
            HeaderValue::from_static("conversation-panel"),
        );
        let initiator = if is_agent { "agent" } else { "user" };
        headers.insert("x-initiator", HeaderValue::from_static(initiator));
        if has_vision {
            headers.insert("copilot-vision-request", HeaderValue::from_static("true"));
        }
        Ok(headers)
    }

    pub(crate) fn invalidate(&self, path: &Path) {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(path);
    }
}
