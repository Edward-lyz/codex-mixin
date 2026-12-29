use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use crate::error::ErrorReason;
use anyhow::{Context, bail, ensure};
use codex_mixin_platform::oauth as platform;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::oauth::{
    account_id_from_claims, decode_jwt_payload, extract_oauth_error, open_browser_best_effort,
    pkce_pair, random_base64url, receive_oauth_callback,
};

const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const ISSUER: &str = "https://auth.openai.com";
const RESOURCE: &str = "https://api.openai.com/v1";
const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
const AGENT_NAME_HINT: &str = "codex-mixin";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const REQUIRED_SCOPE: &str = "chatgpt.tokens.use.direct";
const REFRESH_WINDOW_SECONDS: i64 = 180;

pub(crate) fn existing_client_id(path: &Path) -> Option<String> {
    let document: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    field(&document, "client_id").map(str::to_owned)
}

pub(crate) fn local_oauth_ready(path: &Path) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|document| {
            field(&document, "client_id").is_some()
                && (field(&document, "refresh_token").is_some() || access_valid(&document, 0))
        })
}

pub(crate) async fn login_chatgpt_api<F>(
    existing_client_id: Option<&str>,
    timeout: Duration,
    on_url: F,
) -> anyhow::Result<Value>
where
    F: FnOnce(&str),
{
    let listener = match TcpListener::bind(("127.0.0.1", 1455)).await {
        Ok(listener) => listener,
        Err(_) => TcpListener::bind(("127.0.0.1", 0)).await?,
    };
    let redirect_uri = format!(
        "http://127.0.0.1:{}/auth/callback",
        listener.local_addr()?.port()
    );
    let (verifier, challenge) = pkce_pair();
    let state = random_base64url(32);
    let nonce = random_base64url(32);
    let host_id = tokio::task::spawn_blocking(platform::chatgpt_api_host_id).await??;
    let prior_client_id = existing_client_id.filter(|id| !id.trim().is_empty());
    let requested_client_id = prior_client_id.unwrap_or(DYNAMIC_CLIENT_ID);
    let mut url = url::Url::parse(AUTHORIZE_URL)?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", requested_client_id),
        ("ext_agent_host_id", &host_id),
        ("response_type", "code"),
        ("redirect_uri", &redirect_uri),
        ("resource", RESOURCE),
        ("scope", SCOPE),
        ("state", &state),
        ("nonce", &nonce),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ]);
    if requested_client_id == DYNAMIC_CLIENT_ID {
        url.query_pairs_mut()
            .append_pair("agent_name_hint", AGENT_NAME_HINT);
    }
    on_url(url.as_str());
    open_browser_best_effort(url.as_str());
    let callback = receive_oauth_callback(Some(listener), &state, timeout, true).await?;
    let client_id = callback
        .client_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .or(prior_client_id)
        .filter(|id| *id != DYNAMIC_CLIENT_ID)
        .context("ChatGPT API authorization did not return a client ID")?;
    let client = crate::platform::proxy::auto_proxy(reqwest::Client::builder()).build()?;
    let response = request_token(
        &client,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", &callback.code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect_uri),
            ("resource", RESOURCE),
        ],
    )
    .await?;
    let id_token = field(&response, "id_token").context("ChatGPT API response has no ID token")?;
    let claims = validate_id_token(id_token, client_id, Some(&nonce))?;
    let mut document = json!({
        "client_id": client_id,
        "id_token": id_token,
        "refresh_token": field(&response, "refresh_token")
            .context("ChatGPT API response has no refresh token")?,
        "scope": field(&response, "scope").unwrap_or(SCOPE),
        "email": claims["email"].as_str(),
        "account_id": account_id_from_claims(&claims),
    });
    update_access_token(&mut document, &response)?;
    Ok(document)
}

fn field<'a>(document: &'a Value, name: &str) -> Option<&'a str> {
    document[name]
        .as_str()
        .filter(|value| !value.trim().is_empty())
}

fn validate_id_token(token: &str, client_id: &str, nonce: Option<&str>) -> anyhow::Result<Value> {
    let claims = decode_jwt_payload(token).context("invalid ChatGPT API ID token")?;
    ensure!(
        claims["iss"].as_str() == Some(ISSUER),
        "invalid ChatGPT API ID token issuer"
    );
    let audience = &claims["aud"];
    ensure!(
        audience.as_str() == Some(client_id)
            || audience
                .as_array()
                .is_some_and(|items| { items.iter().any(|item| item.as_str() == Some(client_id)) }),
        "invalid ChatGPT API ID token audience"
    );
    if let Some(expected) = nonce {
        ensure!(
            claims["nonce"].as_str() == Some(expected),
            "invalid ChatGPT API ID token nonce"
        );
    }
    ensure!(
        claims["exp"]
            .as_i64()
            .is_some_and(|exp| exp > chrono::Utc::now().timestamp() - 60),
        "ChatGPT API ID token is expired or has no expiry"
    );
    Ok(claims)
}

async fn request_token(client: &reqwest::Client, form: &[(&str, &str)]) -> anyhow::Result<Value> {
    let response = client
        .post(TOKEN_URL)
        .header(ACCEPT, "application/json")
        .timeout(Duration::from_secs(20))
        .form(form)
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        if extract_oauth_error(&body)
            .as_deref()
            .is_some_and(is_dead_refresh_code)
        {
            bail!(ErrorReason::LoginRequired.error(
                "ChatGPT API login expired; re-authorize this provider with the sign-in command"
            ));
        }
        bail!(
            ErrorReason::from_status(status)
                .error(format!("ChatGPT API token endpoint returned {status}"))
        );
    }
    let document: Value =
        serde_json::from_str(&body).context("invalid ChatGPT API token response")?;
    if let Some(scope) = document.get("scope") {
        ensure!(
            scope.as_str().is_some_and(|scope| scope
                .split_ascii_whitespace()
                .any(|item| item == REQUIRED_SCOPE)),
            "ChatGPT API authorization did not grant {REQUIRED_SCOPE}"
        );
    }
    Ok(document)
}

fn is_dead_refresh_code(code: &str) -> bool {
    let code = code.split_once(':').map_or(code, |(code, _)| code).trim();
    matches!(
        code,
        "invalid_grant"
            | "invalid_refresh_token"
            | "token_expired"
            | "refresh_token_expired"
            | "refresh_token_invalidated"
            | "refresh_token_reused"
    )
}

fn update_access_token(document: &mut Value, response: &Value) -> anyhow::Result<()> {
    let now = chrono::Utc::now();
    let token =
        field(response, "access_token").context("ChatGPT API response has no access token")?;
    let expires_at = response["expires_in"]
        .as_i64()
        .filter(|seconds| *seconds > 0)
        .and_then(|seconds| now.timestamp().checked_add(seconds))
        .or_else(|| decode_jwt_payload(token)?.get("exp")?.as_i64())
        .filter(|expiry| *expiry > now.timestamp())
        .context("ChatGPT API response has no usable access token expiry")?;
    document["access_token"] = json!(token);
    document["expires_at"] = json!(expires_at);
    document["updated_at"] = json!(now.to_rfc3339());
    Ok(())
}

async fn read(path: &Path) -> anyhow::Result<Value> {
    let bytes = tokio::fs::read(path)
        .await
        .context("read ChatGPT API OAuth credentials")?;
    serde_json::from_slice(&bytes).context("invalid ChatGPT API OAuth credentials")
}

async fn save(path: PathBuf, document: &Value) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(document)?;
    tokio::task::spawn_blocking(move || platform::save_oauth(&path, &bytes)).await?
}

fn access_valid(document: &Value, margin: i64) -> bool {
    field(document, "access_token").is_some()
        && document["expires_at"]
            .as_i64()
            .is_some_and(|expiry| expiry > chrono::Utc::now().timestamp() + margin)
}

fn rotated(current: &Value, previous: &Value) -> bool {
    current["refresh_token"] != previous["refresh_token"]
        || current["access_token"] != previous["access_token"]
        || current["client_id"] != previous["client_id"]
}

async fn refresh(
    path: PathBuf,
    client: reqwest::Client,
    previous: Value,
    force: bool,
) -> anyhow::Result<Value> {
    let lock_path = path.clone();
    let _lock = tokio::task::spawn_blocking(move || platform::lock_oauth(&lock_path)).await??;
    let mut current = read(&path).await?;
    if access_valid(&current, REFRESH_WINDOW_SECONDS) && (!force || rotated(&current, &previous)) {
        return Ok(current);
    }
    let refresh_token = field(&current, "refresh_token").ok_or_else(|| {
        ErrorReason::LoginRequired
            .error("ChatGPT API refresh token is missing; re-authorize this provider")
    })?;
    let client_id = field(&current, "client_id").context("ChatGPT API client ID is missing")?;
    let response = request_token(
        &client,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("resource", RESOURCE),
        ],
    )
    .await?;
    let on_disk = read(&path).await?;
    if rotated(&on_disk, &current) {
        ensure!(
            access_valid(&on_disk, 0),
            "ChatGPT API credentials changed during refresh; retry the request"
        );
        return Ok(on_disk);
    }
    if let Some(id_token) = field(&response, "id_token") {
        let claims = validate_id_token(id_token, client_id, None)?;
        if let Some(account_id) = account_id_from_claims(&claims) {
            ensure!(
                field(&current, "account_id").is_none_or(|expected| expected == account_id),
                "ChatGPT API refresh returned a different account"
            );
            current["account_id"] = json!(account_id);
        }
        if let Some(email) = claims["email"].as_str() {
            current["email"] = json!(email);
        }
        current["id_token"] = json!(id_token);
    }
    for key in ["refresh_token", "scope"] {
        if let Some(value) = field(&response, key) {
            current[key] = json!(value);
        }
    }
    update_access_token(&mut current, &response)?;
    save(path, &current).await?;
    Ok(current)
}

struct CachedToken {
    headers: HeaderMap,
    expires_at: i64,
    version: Option<(SystemTime, u64)>,
}

pub(crate) struct ChatGptApiAuthStore {
    tokens: Mutex<HashMap<PathBuf, CachedToken>>,
}

impl ChatGptApiAuthStore {
    pub(crate) fn new() -> Self {
        Self {
            tokens: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn bearer_headers(
        &self,
        path: &Path,
        client: &reqwest::Client,
    ) -> anyhow::Result<HeaderMap> {
        self.headers(path, client, false).await
    }

    pub(crate) async fn force_refresh_headers(
        &self,
        path: &Path,
        client: &reqwest::Client,
    ) -> anyhow::Result<HeaderMap> {
        self.invalidate(path);
        self.headers(path, client, true).await
    }

    pub(crate) fn invalidate(&self, path: &Path) {
        self.tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(path);
    }

    async fn headers(
        &self,
        path: &Path,
        client: &reqwest::Client,
        force: bool,
    ) -> anyhow::Result<HeaderMap> {
        let version = file_version(path).await;
        if !force
            && version.is_some()
            && let Some(headers) = self.cached_headers(path, version)
        {
            return Ok(headers);
        }
        let previous = read(path).await?;
        let (document, version) = if force || !access_valid(&previous, REFRESH_WINDOW_SECONDS) {
            let refreshed = tokio::spawn(refresh(path.to_owned(), client.clone(), previous, force))
                .await
                .context("join ChatGPT API OAuth refresh")??;
            // A rotating write can race a login immediately after the lock is
            // released. Cache only a document paired with its original version.
            (refreshed, None)
        } else {
            (previous, version)
        };
        let token = field(&document, "access_token").ok_or_else(|| {
            ErrorReason::LoginRequired.error("ChatGPT API access token is missing")
        })?;
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
        value.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, value);
        let expires_at = document["expires_at"]
            .as_i64()
            .context("ChatGPT API token expiry is missing")?;
        if version.is_some() {
            self.tokens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    path.to_owned(),
                    CachedToken {
                        headers: headers.clone(),
                        expires_at,
                        version,
                    },
                );
        }
        Ok(headers)
    }

    fn cached_headers(&self, path: &Path, version: Option<(SystemTime, u64)>) -> Option<HeaderMap> {
        let tokens = self
            .tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tokens
            .get(path)
            .filter(|cached| {
                cached.version == version
                    && cached.expires_at > chrono::Utc::now().timestamp() + REFRESH_WINDOW_SECONDS
            })
            .map(|cached| cached.headers.clone())
    }
}

async fn file_version(path: &Path) -> Option<(SystemTime, u64)> {
    let metadata = tokio::fs::metadata(path).await.ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}
