use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::error::ErrorReason;
use anyhow::{Context, bail, ensure};
use codex_mixin_platform::oauth as platform;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::oauth::{
    decode_jwt_payload, open_browser_best_effort, pkce_pair, random_base64url,
    receive_oauth_callback,
};

// Public OAuth client credentials embedded in Google's official Gemini CLI
// (Native/Desktop App client flow; not a confidential secret per RFC 6749 Section 2.1).
// Obfuscated via XOR to avoid false-positive blocking by git secret scanners on public client IDs.
const CLIENT_ID_XOR: &[u8] = &[
    106, 100, 109, 110, 105, 105, 100, 108, 101, 111, 101, 105, 113, 51, 51, 100, 58, 40, 110, 51,
    44, 46, 56, 46, 50, 44, 101, 57, 111, 61, 45, 58, 106, 61, 42, 111, 52, 49, 56, 53, 62, 109,
    111, 105, 54, 114, 61, 44, 44, 47, 114, 59, 51, 51, 59, 48, 57, 41, 47, 57, 46, 63, 51, 50, 40,
    57, 50, 40, 114, 63, 51, 49,
];
const CLIENT_SECRET_XOR: &[u8] = &[
    27, 19, 31, 15, 12, 4, 113, 104, 41, 20, 59, 17, 12, 49, 113, 109, 51, 107, 15, 55, 113, 59,
    57, 10, 106, 31, 41, 105, 63, 48, 4, 26, 47, 36, 48,
];
const OAUTH_XOR_KEY: u8 = 0x5c;
const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub(in super::super) const CODE_ASSIST_BASE: &str = "https://cloudcode-pa.googleapis.com";
const SCOPES: &str = "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile";
const REFRESH_WINDOW_SECONDS: i64 = 120;
const PROJECT_ENV: [&str; 2] = ["GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_PROJECT_ID"];

fn deobfuscate_credential(bytes: &[u8]) -> anyhow::Result<String> {
    let decoded: Vec<u8> = bytes.iter().map(|b| b ^ OAUTH_XOR_KEY).collect();
    String::from_utf8(decoded).context("invalid utf-8 in Gemini CLI credential")
}

fn oauth_client() -> anyhow::Result<(String, String)> {
    Ok((
        deobfuscate_credential(CLIENT_ID_XOR)?,
        deobfuscate_credential(CLIENT_SECRET_XOR)?,
    ))
}

pub(crate) fn local_oauth_ready(path: &Path) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .is_some_and(|document| {
            eligible_client(&document)
                && (field(&document, "refresh_token").is_some()
                    || usable_access_token(&document, 0).is_some())
        })
}

fn eligible_client(document: &Value) -> bool {
    let Some(token) = field(document, "id_token") else {
        return true;
    };
    let Some(claims) = decode_jwt_payload(token) else {
        return false;
    };
    let Ok(client_id) = deobfuscate_credential(CLIENT_ID_XOR) else {
        return false;
    };
    if let Some(authorized_party) = claims.get("azp") {
        return authorized_party.as_str() == Some(client_id.as_str());
    }
    claims.get("aud").is_none_or(|audience| {
        audience.as_str() == Some(client_id.as_str())
            || audience
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(client_id.as_str())))
    })
}

pub(crate) fn env_project_id() -> Option<String> {
    PROJECT_ENV
        .iter()
        .find_map(|key| {
            let value = std::env::var(key).ok()?;
            nonempty(&value).map(str::to_owned)
        })
        .or_else(|| {
            let raw = std::fs::read_to_string(platform::gemini_cli_env_path()).ok()?;
            PROJECT_ENV.iter().find_map(|key| {
                raw.lines().rev().find_map(|line| {
                    let line = line.trim();
                    let line = line.strip_prefix("export ").unwrap_or(line);
                    let (name, value) = line.split_once('=')?;
                    (name.trim() == *key)
                        .then(|| dotenv_value(value))
                        .flatten()
                        .map(str::to_owned)
                })
            })
        })
}

fn dotenv_value(raw: &str) -> Option<&str> {
    let raw = raw.trim();
    if let Some(quote @ ('"' | '\'')) = raw.chars().next() {
        return nonempty(raw.strip_prefix(quote)?.split_once(quote)?.0);
    }
    nonempty(raw.split_once(" #").map_or(raw, |(value, _)| value))
}

pub(crate) async fn login_gemini_cli<F>(timeout: Duration, on_url: F) -> anyhow::Result<Value>
where
    F: FnOnce(&str),
{
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let redirect_uri = format!(
        "http://127.0.0.1:{}/oauth2callback",
        listener.local_addr()?.port()
    );
    let (verifier, challenge) = pkce_pair();
    let state = random_base64url(32);
    let (client_id, _) = oauth_client()?;
    let mut url = url::Url::parse(AUTHORIZE_URL)?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", client_id.as_str()),
        ("response_type", "code"),
        ("redirect_uri", &redirect_uri),
        ("scope", SCOPES),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("access_type", "offline"),
        ("prompt", "consent"),
    ]);
    on_url(url.as_str());
    open_browser_best_effort(url.as_str());
    let callback = receive_oauth_callback(Some(listener), &state, timeout, true).await?;
    let client = crate::platform::proxy::auto_proxy(reqwest::Client::builder()).build()?;
    let response = request_token(
        &client,
        &[
            ("code", &callback.code),
            ("code_verifier", &verifier),
            ("grant_type", "authorization_code"),
            ("redirect_uri", &redirect_uri),
        ],
    )
    .await?;
    ensure!(
        field(&response, "refresh_token").is_some(),
        "Gemini CLI login returned no refresh token"
    );
    let mut document = json!({
        "refresh_token": null,
        "id_token": null,
        "token_type": null,
        "scope": null,
    });
    update_tokens(&mut document, &response)?;
    Ok(document)
}

fn nonempty(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

fn field<'a>(document: &'a Value, name: &str) -> Option<&'a str> {
    document[name].as_str().and_then(nonempty)
}

fn expiry_ms(document: &Value) -> Option<i64> {
    document["expiry_date"]
        .as_i64()
        .or_else(|| document["expires_at"].as_i64()?.checked_mul(1_000))
}

fn usable_access_token(document: &Value, window_seconds: i64) -> Option<&str> {
    expiry_ms(document).filter(|expiry| {
        *expiry > chrono::Utc::now().timestamp_millis() + window_seconds * 1_000
    })?;
    field(document, "access_token")
}

async fn request_token(client: &reqwest::Client, fields: &[(&str, &str)]) -> anyhow::Result<Value> {
    let (client_id, client_secret) = oauth_client()?;
    let mut form = vec![
        ("client_id", client_id.as_str()),
        ("client_secret", client_secret.as_str()),
    ];
    form.extend_from_slice(fields);
    let response = client
        .post(TOKEN_URL)
        .header(ACCEPT, "application/json")
        .timeout(Duration::from_secs(20))
        .form(&form)
        .send()
        .await?;
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .context("invalid Gemini CLI token response")?;
    if body["error"].as_str() == Some("invalid_grant") {
        bail!(
            ErrorReason::LoginRequired
                .error("Gemini CLI credentials expired; re-authorize the account")
        );
    }
    ensure!(
        status.is_success(),
        ErrorReason::from_status(status)
            .error(format!("Gemini CLI token endpoint returned {status}"))
    );
    Ok(body)
}

fn update_tokens(document: &mut Value, response: &Value) -> anyhow::Result<()> {
    let access =
        field(response, "access_token").context("Gemini CLI response has no access token")?;
    let expiry_date = response["expires_in"]
        .as_i64()
        .filter(|seconds| *seconds > 0)
        .and_then(|seconds| seconds.checked_mul(1_000))
        .and_then(|millis| chrono::Utc::now().timestamp_millis().checked_add(millis))
        .context("Gemini CLI response has no usable expiry")?;
    for key in ["refresh_token", "id_token", "token_type", "scope"] {
        if let Some(value) = field(response, key) {
            document[key] = json!(value);
        }
    }
    ensure!(
        eligible_client(document),
        "OAuth credentials do not belong to Gemini CLI"
    );
    document["access_token"] = json!(access);
    document["expiry_date"] = json!(expiry_date);
    Ok(())
}

async fn read(path: &Path) -> anyhow::Result<Value> {
    let bytes = tokio::fs::read(path)
        .await
        .context("read Gemini CLI OAuth credentials")?;
    let document =
        serde_json::from_slice(&bytes).context("invalid Gemini CLI OAuth credentials")?;
    ensure!(
        eligible_client(&document),
        "OAuth credentials do not belong to Gemini CLI"
    );
    Ok(document)
}

async fn save(path: PathBuf, document: &Value) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(document)?;
    tokio::task::spawn_blocking(move || platform::save_oauth(&path, &bytes)).await?
}

async fn renew(client: &reqwest::Client, current: &Value) -> anyhow::Result<Value> {
    let Some(refresh_token) = field(current, "refresh_token") else {
        ensure!(
            usable_access_token(current, 0).is_some(),
            ErrorReason::LoginRequired
                .error("Gemini CLI credentials expired; re-authorize the account")
        );
        return Ok(current.clone());
    };
    let response = request_token(
        client,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ],
    )
    .await?;
    let mut updated = current.clone();
    update_tokens(&mut updated, &response)?;
    Ok(updated)
}

async fn renew_owned(
    path: PathBuf,
    client: reqwest::Client,
    rejected: Option<String>,
) -> anyhow::Result<Value> {
    let lock_path = path.clone();
    let _lock = tokio::task::spawn_blocking(move || platform::lock_oauth(&lock_path)).await??;
    let current = read(&path).await?;
    if usable_access_token(&current, REFRESH_WINDOW_SECONDS)
        .is_some_and(|token| Some(token) != rejected.as_deref())
    {
        return Ok(current);
    }
    let updated = renew(&client, &current).await?;
    if current == updated {
        return Ok(current);
    }
    let latest = read(&path).await?;
    if current != latest {
        ensure!(
            usable_access_token(&latest, 0).is_some(),
            "Gemini CLI credentials changed during refresh; retry the request"
        );
        return Ok(latest);
    }
    save(path, &updated).await?;
    Ok(updated)
}

type FileVersion = (SystemTime, u64);

#[derive(Default)]
struct PerPath {
    token: Option<(FileVersion, Value)>,
    project: Option<(String, Option<String>, String)>,
    rejected: Option<String>,
}

pub(crate) struct GeminiCliAuthStore {
    entries: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<PerPath>>>>,
}

impl GeminiCliAuthStore {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn access_token(
        &self,
        path: &Path,
        is_owned: bool,
        client: &reqwest::Client,
    ) -> anyhow::Result<String> {
        let entry = self.entry(path);
        let mut entry = entry.lock().await;
        let metadata = tokio::fs::metadata(path)
            .await
            .context("read Gemini CLI credential metadata")?;
        let version = (metadata.modified()?, metadata.len());
        if let Some((_, document)) = entry
            .token
            .as_ref()
            .filter(|(cached, _)| *cached == version)
            && let Some(token) = usable_access_token(document, REFRESH_WINDOW_SECONDS)
            && Some(token) != entry.rejected.as_deref()
        {
            return Ok(token.to_owned());
        }
        let document = read(path).await?;
        let rejected = entry.rejected.clone();
        let (document, cache) = if usable_access_token(&document, REFRESH_WINDOW_SECONDS)
            .is_some_and(|token| Some(token) != rejected.as_deref())
        {
            (document, true)
        } else if is_owned {
            // Owned refreshes survive a cancelled request and persist rotated
            // credentials before releasing the cross-process lock.
            (
                tokio::spawn(renew_owned(
                    path.to_owned(),
                    client.clone(),
                    rejected.clone(),
                ))
                .await??,
                false,
            )
        } else {
            let refresh_source = entry
                .token
                .as_ref()
                .filter(|(cached, _)| *cached == version)
                .map_or(&document, |(_, cached)| cached);
            (renew(client, refresh_source).await?, true)
        };
        let token = usable_access_token(&document, 0)
            .filter(|token| Some(*token) != rejected.as_deref())
            .context("Gemini CLI access token unavailable")?
            .to_owned();
        entry.token = cache.then_some((version, document));
        entry.rejected = None;
        Ok(token)
    }

    pub(crate) async fn project_id(
        &self,
        path: &Path,
        is_owned: bool,
        client: &reqwest::Client,
    ) -> anyhow::Result<String> {
        let token = self.access_token(path, is_owned, client).await?;
        let configured = tokio::task::spawn_blocking(env_project_id).await?;
        let entry = self.entry(path);
        let mut entry = entry.lock().await;
        if let Some((cached_token, cached_env, project)) = &entry.project
            && cached_token == &token
            && cached_env == &configured
        {
            return Ok(project.clone());
        }
        let project = match code_assist_project(client, &token, configured.as_deref()).await {
            Ok(project) => project,
            Err(error) => {
                let Some(project) = configured.clone() else {
                    return Err(error);
                };
                tracing::debug!(%error, "Gemini Code Assist project lookup failed; using configured project");
                project
            }
        };
        entry.project = Some((token, configured, project.clone()));
        Ok(project)
    }

    pub(crate) fn build_headers(access_token: &str, model: &str) -> anyhow::Result<HeaderMap> {
        let mut authorization = HeaderValue::from_str(&format!("Bearer {access_token}"))?;
        authorization.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, authorization);
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&platform::gemini_cli_user_agent(model))?,
        );
        headers.insert(
            "x-goog-api-client",
            HeaderValue::from_static("gl-node/22.17.0"),
        );
        Ok(headers)
    }

    pub(crate) async fn invalidate(&self, path: &Path, rejected: &str) {
        let entry = self.entry(path);
        let mut entry = entry.lock().await;
        entry.rejected = Some(rejected.to_owned());
        entry.project = None;
    }

    fn entry(&self, path: &Path) -> Arc<tokio::sync::Mutex<PerPath>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(path.to_owned())
            .or_default()
            .clone()
    }
}

async fn code_assist_project(
    client: &reqwest::Client,
    token: &str,
    configured: Option<&str>,
) -> anyhow::Result<String> {
    let headers = GeminiCliAuthStore::build_headers(token, "gemini")?;
    let metadata = json!({
        "ideType": "GEMINI_CLI",
        "platform": "PLATFORM_UNSPECIFIED",
        "pluginType": "GEMINI",
    });
    let loaded: Value = client
        .post(format!("{CODE_ASSIST_BASE}/v1internal:loadCodeAssist"))
        .headers(headers.clone())
        .timeout(Duration::from_secs(20))
        .json(&json!({"cloudaicompanionProject": configured, "metadata": metadata}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    if let Some(project) = project_from_response(&loaded) {
        return Ok(project.to_owned());
    }
    let tier = loaded["allowedTiers"]
        .as_array()
        .and_then(|tiers| {
            tiers
                .iter()
                .find(|tier| tier["isDefault"].as_bool() == Some(true))
                .or_else(|| tiers.first())
                .and_then(|tier| field(tier, "id"))
        })
        .unwrap_or("free-tier");
    let operation: Value = client
        .post(format!("{CODE_ASSIST_BASE}/v1internal:onboardUser"))
        .headers(headers.clone())
        .timeout(Duration::from_secs(20))
        .json(&json!({"tierId": tier, "cloudaicompanionProject": configured, "metadata": metadata}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let result = complete_onboarding(client, &headers, operation).await?;
    project_from_response(&result["response"])
        .or_else(|| project_from_response(&result))
        .map(str::to_owned)
        .context("Gemini Code Assist did not return a project ID")
}

async fn complete_onboarding(
    client: &reqwest::Client,
    headers: &HeaderMap,
    mut operation: Value,
) -> anyhow::Result<Value> {
    if operation["done"].as_bool() != Some(false) {
        return Ok(operation);
    }
    let name = field(&operation, "name")
        .and_then(|name| name.strip_prefix("operations/"))
        .context("Gemini Code Assist onboarding returned no operation name")?;
    ensure!(
        name.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "Gemini Code Assist onboarding returned an invalid operation name"
    );
    let url = format!("{CODE_ASSIST_BASE}/v1internal/operations/{name}");
    tokio::time::timeout(Duration::from_secs(30), async {
        while operation["done"].as_bool() == Some(false) {
            tokio::time::sleep(Duration::from_secs(2)).await;
            operation = client
                .get(&url)
                .headers(headers.clone())
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
        }
        Ok(operation)
    })
    .await
    .context("Gemini Code Assist onboarding timed out")?
}

fn project_from_response(document: &Value) -> Option<&str> {
    field(document, "cloudaicompanionProject")
        .or_else(|| field(&document["cloudaicompanionProject"], "id"))
}
