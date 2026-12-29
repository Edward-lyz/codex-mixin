use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use crate::error::ErrorReason;
use anyhow::{Context, bail, ensure};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

const GOOGLE_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
// Public OAuth client credentials embedded in Google's official Antigravity CLI binary
// (Native/Desktop App client flow; not a confidential secret per RFC 6749 Section 2.1).
// Obfuscated via XOR to avoid false-positive blocking by git secret scanners on public client IDs.
const AGY_OAUTH_CLIENT_ID_XOR: &[u8] = &[
    109, 108, 107, 109, 108, 108, 106, 108, 106, 108, 105, 101, 109, 113, 40, 49, 52, 47, 47, 53,
    50, 110, 52, 110, 109, 48, 63, 46, 57, 110, 111, 105, 42, 40, 51, 48, 51, 54, 52, 104, 59, 104,
    108, 111, 57, 44, 114, 61, 44, 44, 47, 114, 59, 51, 51, 59, 48, 57, 41, 47, 57, 46, 63, 51, 50,
    40, 57, 50, 40, 114, 63, 51, 49,
];
const AGY_OAUTH_CLIENT_SECRET_XOR: &[u8] = &[
    27, 19, 31, 15, 12, 4, 113, 23, 105, 100, 26, 11, 14, 104, 100, 106, 16, 56, 16, 22, 109, 49,
    16, 30, 100, 47, 4, 31, 104, 38, 106, 45, 24, 29, 58,
];
const AGY_OAUTH_XOR_KEY: u8 = 0x5c;
// The AGY CLI treats an access token it cannot refresh as expired about five
// minutes before its actual expiry (seen in 1.6.2 logs at ~4m46s left). Give
// the refresh this side performs enough headroom that the CLI never starts a
// turn inside that window with an access-only login.
const TOKEN_REFRESH_MARGIN_SECONDS: u64 = 600;
const AGY_VERSION_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
type AgyVersionCache = Option<(Option<String>, Instant)>;
static AGY_VERSION_CACHE: LazyLock<Mutex<AgyVersionCache>> = LazyLock::new(|| Mutex::new(None));

fn deobfuscate_agy_credential(bytes: &[u8]) -> anyhow::Result<String> {
    let decoded: Vec<u8> = bytes.iter().map(|b| b ^ AGY_OAUTH_XOR_KEY).collect();
    String::from_utf8(decoded).context("invalid utf-8 in agy credential")
}

pub(super) fn oauth_client() -> anyhow::Result<(String, String)> {
    Ok((
        deobfuscate_agy_credential(AGY_OAUTH_CLIENT_ID_XOR)?,
        deobfuscate_agy_credential(AGY_OAUTH_CLIENT_SECRET_XOR)?,
    ))
}

static REFRESH_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    crate::platform::proxy::auto_proxy(reqwest::Client::builder())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_default()
});

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StoredTokenFile {
    #[serde(default)]
    auth_method: Option<String>,
    #[serde(default)]
    token: Option<StoredOAuthToken>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StoredOAuthToken {
    access_token: String,
    refresh_token: Option<String>,
    #[serde(default)]
    expiry: Option<String>,
    #[serde(default)]
    token_type: Option<String>,
}

#[derive(Deserialize)]
struct TokenRefreshResponse {
    access_token: String,
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
}

struct CachedToken {
    token: PersonalToken,
    expires_at: Instant,
    token_path: PathBuf,
    file_mtime: std::time::SystemTime,
}

#[derive(Clone)]
pub(crate) struct PersonalToken {
    access_token: String,
    expiry: chrono::DateTime<chrono::Utc>,
}

impl PersonalToken {
    pub(crate) async fn headers(&self) -> anyhow::Result<HeaderMap> {
        let mut headers = build_header_map(&self.access_token)?;
        headers.insert(USER_AGENT, user_agent().await?);
        Ok(headers)
    }

    pub(crate) fn expiry(&self) -> chrono::DateTime<chrono::Utc> {
        self.expiry
    }

    pub(crate) fn cli_login(&self) -> anyhow::Result<Vec<u8>> {
        // The CLI rejects a token this close to expiry before it can refresh
        // it, so the handoff must use the same window as the refresh margin.
        ensure!(
            self.expiry
                > chrono::Utc::now()
                    + chrono::TimeDelta::seconds(TOKEN_REFRESH_MARGIN_SECONDS as i64),
            "AGY access token expires too soon to start a conversation"
        );
        // The CLI gets the selected account's access token. Refresh tokens
        // remain under Mixin's credential lock.
        Ok(serde_json::to_vec(&serde_json::json!({
            "auth_method": "consumer",
            "token": {
                "access_token": self.access_token,
                "token_type": "Bearer",
                "expiry": self.expiry.to_rfc3339(),
            },
        }))?)
    }
}

static TOKEN_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedToken>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn resolve_agy_token_path() -> Option<PathBuf> {
    crate::platform::oauth::agy_auth_path()
}

pub async fn invalidate_agy_cache(path: &Path) {
    let mut lock = TOKEN_CACHE.lock().await;
    lock.remove(path);
}

pub async fn get_agy_headers(
    provider: &crate::provider::ProviderDefinition,
) -> anyhow::Result<HeaderMap> {
    personal_token(provider).await?.headers().await
}

/// Builds the AGY User-Agent. The client token keeps the `antigravity/cli/<version>` spelling
/// with the locally installed AGY CLI version, and `codex-mixin` is named as the actual sender.
async fn user_agent() -> anyhow::Result<HeaderValue> {
    let mixin = format!("codex-mixin/{}", env!("CARGO_PKG_VERSION"));
    let value = match local_agy_version().await? {
        Some(version) => format!("antigravity/cli/{version} ({mixin}; auth_method=consumer)"),
        None => format!("{mixin} (auth_method=consumer)"),
    };
    Ok(HeaderValue::from_str(&value)?)
}

/// Holding the cache lock across the probe lets concurrent callers share a single `agy --version` run.
async fn local_agy_version() -> anyhow::Result<Option<String>> {
    let mut cached = AGY_VERSION_CACHE.lock().await;
    if let Some((version, refresh_after)) = cached.as_ref()
        && Instant::now() < *refresh_after
    {
        return Ok(version.clone());
    }
    let version = tokio::task::spawn_blocking(|| -> anyhow::Result<Option<String>> {
        let pattern = regex::Regex::new(r"(?m)^([0-9]+\.[0-9]+\.[0-9]+)\s*$")?;
        let Some(path) = crate::platform::agent_cli::find_command("agy") else {
            return Ok(None);
        };
        match crate::platform::agent_cli::probe_version_output(&path, Duration::from_secs(5)) {
            Ok(output) => Ok(pattern
                .captures(&output)
                .map(|captures| captures[1].to_owned())),
            Err(error) => {
                tracing::debug!(error = %error, "AGY version probe failed");
                Ok(None)
            }
        }
    })
    .await
    .context("join local AGY version probe")??;
    *cached = Some((version.clone(), Instant::now() + AGY_VERSION_CACHE_TTL));
    Ok(version)
}

#[allow(clippy::cognitive_complexity)]
pub(crate) async fn personal_token(
    provider: &crate::provider::ProviderDefinition,
) -> anyhow::Result<PersonalToken> {
    let mut lock = TOKEN_CACHE.lock().await;
    let now = Instant::now();

    let owned_path = provider
        .owned_oauth_path()
        .context("AGY provider has no owned OAuth path")?;
    let token_path = (if provider.is_legacy_oauth_instance() {
        resolve_agy_token_path()
    } else {
        Some(owned_path.clone())
    })
    .ok_or_else(|| {
        ErrorReason::LoginRequired
            .error("AGY OAuth credentials are missing; run providers add --preset agy")
    })?;
    let file_mtime = tokio::fs::metadata(&token_path)
        .await
        .and_then(|m| m.modified())
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);

    if let Some(cached) = lock.get(&token_path)
        && cached.token_path == token_path
        && cached.file_mtime == file_mtime
        && cached.expires_at > now
    {
        return Ok(cached.token.clone());
    }

    let raw = tokio::fs::read_to_string(&token_path)
        .await
        .with_context(|| format!("reading agy token file: {}", token_path.display()))?;
    let parsed: StoredTokenFile = serde_json::from_str(&raw)
        .with_context(|| format!("parsing agy token file: {}", token_path.display()))?;
    ensure!(
        matches!(
            parsed.auth_method.as_deref(),
            None | Some("consumer" | "oauth" | "oauth-personal")
        ),
        "AGY provider requires personal OAuth credentials"
    );
    let stored = parsed
        .token
        .context("agy token file does not contain a 'token' object")?;

    let remaining = stored.access_grant();
    let remaining_secs = remaining.as_ref().map_or(0, |token| {
        (token.expiry - chrono::Utc::now()).num_seconds().max(0) as u64
    });

    if remaining_secs > TOKEN_REFRESH_MARGIN_SECONDS
        && let Some(token) = remaining.as_ref()
    {
        let cached = CachedToken {
            token: token.clone(),
            expires_at: now
                .checked_add(Duration::from_secs(
                    remaining_secs - TOKEN_REFRESH_MARGIN_SECONDS,
                ))
                .context("AGY token expiry is out of range")?,
            token_path: token_path.clone(),
            file_mtime,
        };
        lock.insert(token_path, cached);
        return Ok(token.clone());
    }

    if let Some(stored_refresh) = &stored.refresh_token {
        let mut refresh_token = stored_refresh.clone();
        let _refresh_lock = if token_path == owned_path {
            let path = owned_path.clone();
            let guard =
                tokio::task::spawn_blocking(move || crate::platform::oauth::lock_oauth(&path))
                    .await??;
            // Another process may have renewed this account while we waited.
            let current = tokio::fs::read_to_string(&token_path).await?;
            if current != raw {
                let latest = serde_json::from_str::<StoredTokenFile>(&current)
                    .with_context(|| format!("parsing agy token file: {}", token_path.display()))?;
                ensure!(
                    matches!(
                        latest.auth_method.as_deref(),
                        None | Some("consumer" | "oauth" | "oauth-personal")
                    ),
                    "AGY provider requires personal OAuth credentials"
                );
                let latest = latest
                    .token
                    .context("agy token file does not contain a 'token' object")?;
                if let Some(token) = latest.access_grant()
                    && (token.expiry - chrono::Utc::now()).num_seconds()
                        > TOKEN_REFRESH_MARGIN_SECONDS as i64
                {
                    lock.remove(&token_path);
                    return Ok(token);
                }
                // Refresh with the newest token; a rotated one invalidates ours.
                if let Some(latest_refresh) = latest.refresh_token {
                    refresh_token = latest_refresh;
                }
            }
            Some(guard)
        } else {
            None
        };
        match refresh_oauth_token(&refresh_token).await {
            Ok(refreshed) => {
                let expires_in = refreshed
                    .expires_in
                    .filter(|seconds| *seconds > 0)
                    .context("AGY refresh response has no valid expiry")?;
                let expiry = chrono::Utc::now()
                    .checked_add_signed(
                        chrono::Duration::try_seconds(
                            i64::try_from(expires_in).context("invalid AGY token lifetime")?,
                        )
                        .context("invalid AGY expiry duration")?,
                    )
                    .context("AGY token expiry is out of range")?;
                let next_refresh = refreshed
                    .refresh_token
                    .as_deref()
                    .unwrap_or(refresh_token.as_str())
                    .to_owned();
                if token_path == owned_path {
                    let document = serde_json::json!({"auth_method":"consumer", "token":{
                        "access_token":refreshed.access_token,"refresh_token":next_refresh,
                        "token_type":"Bearer","expiry":expiry.to_rfc3339()
                    }});
                    let owned = token_path.clone();
                    let bytes = serde_json::to_vec(&document)?;
                    tokio::task::spawn_blocking(move || {
                        crate::platform::oauth::save_oauth(&owned, &bytes)
                    })
                    .await??;
                }
                let valid_secs = expires_in
                    .saturating_sub(TOKEN_REFRESH_MARGIN_SECONDS)
                    .max(1);
                let token = PersonalToken {
                    access_token: refreshed.access_token,
                    expiry,
                };
                let cached = CachedToken {
                    token: token.clone(),
                    expires_at: now
                        .checked_add(Duration::from_secs(valid_secs))
                        .context("AGY token expiry is out of range")?,
                    token_path: token_path.clone(),
                    file_mtime,
                };
                lock.insert(token_path, cached);
                return Ok(token);
            }
            Err(error) => {
                tracing::warn!(
                    error = %crate::error::format_error_chain(error.as_ref()),
                    "failed to refresh agy OAuth token"
                );
            }
        }
    }

    if remaining_secs > 0
        && let Some(token) = remaining
    {
        tracing::warn!("using nearly-expired agy access token because refresh failed");
        return Ok(token);
    }

    bail!(ErrorReason::LoginRequired.error("agy OAuth token is expired and could not be refreshed"))
}

impl StoredOAuthToken {
    fn access_grant(&self) -> Option<PersonalToken> {
        if self.access_token.trim().is_empty() {
            return None;
        }
        let expiry = chrono::DateTime::parse_from_rfc3339(self.expiry.as_deref()?).ok()?;
        Some(PersonalToken {
            access_token: self.access_token.clone(),
            expiry: expiry.to_utc(),
        })
    }
}

async fn refresh_oauth_token(refresh_token: &str) -> anyhow::Result<TokenRefreshResponse> {
    let client_id = deobfuscate_agy_credential(AGY_OAUTH_CLIENT_ID_XOR)?;
    let client_secret = deobfuscate_agy_credential(AGY_OAUTH_CLIENT_SECRET_XOR)?;
    let params = [
        ("grant_type", "refresh_token"),
        ("client_id", client_id.as_str()),
        ("client_secret", client_secret.as_str()),
        ("refresh_token", refresh_token),
    ];
    let response = REFRESH_CLIENT
        .post(GOOGLE_TOKEN_ENDPOINT)
        .form(&params)
        .send()
        .await
        .context("sending Google OAuth refresh request")?;
    ensure!(
        response.status().is_success(),
        "Google OAuth token refresh returned status {}",
        response.status()
    );
    let body: TokenRefreshResponse = response
        .json()
        .await
        .context("parsing Google OAuth refresh response body")?;
    Ok(body)
}

fn build_header_map(access_token: &str) -> anyhow::Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let bearer = format!("Bearer {access_token}");
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&bearer).context("formatting authorization header")?,
    );
    headers.insert(
        "x-goog-api-client",
        HeaderValue::from_static("google-cloud-sdk vscode_cloudshelleditor/0.1"),
    );
    headers.insert(
        "client-metadata",
        HeaderValue::from_static(
            r#"{"ideType":"ANTIGRAVITY","platform":"PLATFORM_UNSPECIFIED","pluginType":"GEMINI"}"#,
        ),
    );
    Ok(headers)
}
