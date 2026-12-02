//! Official OAuth credentials shared by discovery, quota and inference.
use anyhow::{Context, ensure};
use reqwest::header::HeaderValue;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::Mutex;

const MAX_AUTH_BYTES: u64 = 1024 * 1024;
const MAX_CATALOG_BYTES: u64 = 8 * 1024 * 1024;
const CODEX_VERSION_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
type CodexVersionCache = Option<(Option<String>, Instant)>;
static CODEX_VERSION_CACHE: LazyLock<Mutex<CodexVersionCache>> = LazyLock::new(|| Mutex::new(None));
pub(crate) struct CachedOfficialAuth {
    path: PathBuf,
    modified: Option<(SystemTime, u64)>,
    expires: Instant,
    authorization: HeaderValue,
    account: Option<HeaderValue>,
}

fn effective_path(path: &Path) -> PathBuf {
    if path == crate::platform::oauth::codex_auth_path() {
        return crate::platform::oauth::official_auth_path();
    }
    path.to_owned()
}

fn read_document(path: &Path) -> anyhow::Result<Option<Value>> {
    use std::io::Read;
    let bytes = match std::fs::File::open(path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(MAX_AUTH_BYTES + 1).read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 <= MAX_AUTH_BYTES,
                "Codex credentials exceed 1 MiB"
            );
            Some(bytes)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::platform::oauth::codex_keyring(path)?
        }
        Err(error) => return Err(error).context("read official OAuth credentials"),
    };
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let document: Value =
        serde_json::from_slice(&bytes).context("invalid official OAuth credentials JSON")?;
    if document.get("tokens").is_none_or(Value::is_null) {
        return Ok(None);
    }
    Ok(Some(document))
}

pub fn available(path: &Path) -> anyhow::Result<bool> {
    available_at(&effective_path(path))
}

pub fn account_id(path: &Path) -> anyhow::Result<Option<String>> {
    account_id_at(&effective_path(path))
}

/// Read the account ID of exactly `path`.
///
/// Unlike [`account_id`], a Codex CLI path is not redirected to Mixin's own
/// login. Provider bindings use this so a stored credential source never
/// silently resolves to a different account.
pub fn account_id_at(path: &Path) -> anyhow::Result<Option<String>> {
    let Some(document) = read_document(path)? else {
        return Ok(None);
    };
    Ok(document_account(&document).map(str::to_owned))
}

/// Whether exactly `path` holds a usable login. See [`account_id_at`].
pub fn available_at(path: &Path) -> anyhow::Result<bool> {
    let Some(document) = read_document(path)? else {
        return Ok(false);
    };
    Ok(document
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .is_some_and(|token| !token.is_empty()))
}

fn auth_pair(document: &Value) -> anyhow::Result<(HeaderValue, Option<HeaderValue>)> {
    let token = document
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("official OAuth access_token is missing")?;
    let account = document_account(document)
        .map(HeaderValue::from_str)
        .transpose()?;
    Ok((format!("Bearer {token}").parse()?, account))
}

pub(crate) async fn headers(
    path: &Path,
    cache: &Mutex<Option<CachedOfficialAuth>>,
) -> anyhow::Result<(HeaderValue, Option<HeaderValue>)> {
    headers_at(&effective_path(path), cache).await
}

/// Read authorization headers from exactly `path`.
///
/// External Codex logins stay read-only: an expired token is reported instead
/// of being refreshed, because rotating it would sign the Codex app out.
pub(crate) async fn headers_at(
    path: &Path,
    cache: &Mutex<Option<CachedOfficialAuth>>,
) -> anyhow::Result<(HeaderValue, Option<HeaderValue>)> {
    headers_checked(path, AccountExpectation::Any, cache).await
}

/// Headers for an instance whose binding names no ChatGPT account.
///
/// The login must still name no account. A credential that later gains an
/// identity was never validated against it, and spending from it would bypass
/// the binding check that marks such logins unverified.
pub(crate) async fn headers_unbound(
    path: &Path,
    cache: &Mutex<Option<CachedOfficialAuth>>,
) -> anyhow::Result<(HeaderValue, Option<HeaderValue>)> {
    headers_checked(path, AccountExpectation::None, cache).await
}

/// Account identity a caller is willing to spend from.
#[derive(Clone, Copy)]
enum AccountExpectation<'a> {
    Any,
    Exact(&'a str),
    None,
}

/// Identity expected from a bound login, checked before a refresh can rotate
/// another account's token.
fn ensure_bound_account(account: Option<&str>, expected: &str) -> anyhow::Result<()> {
    match account {
        Some(found) if found == expected => Ok(()),
        Some(_) => anyhow::bail!(
            "the provider login belongs to a different ChatGPT account; re-authorize the provider"
        ),
        None => anyhow::bail!(
            "the provider login does not name the bound ChatGPT account; re-authorize the provider"
        ),
    }
}

fn ensure_expected_account(
    account: Option<&str>,
    expectation: AccountExpectation<'_>,
) -> anyhow::Result<()> {
    match expectation {
        AccountExpectation::Any => Ok(()),
        AccountExpectation::Exact(expected) => ensure_bound_account(account, expected),
        AccountExpectation::None => match account {
            None => Ok(()),
            Some(_) => anyhow::bail!(
                "the provider login now names a ChatGPT account; re-authorize the provider"
            ),
        },
    }
}

fn document_account(document: &Value) -> Option<&str> {
    document
        .pointer("/tokens/account_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

async fn headers_checked(
    path: &Path,
    expectation: AccountExpectation<'_>,
    cache: &Mutex<Option<CachedOfficialAuth>>,
) -> anyhow::Result<(HeaderValue, Option<HeaderValue>)> {
    let path = path.to_owned();
    let modified = match tokio::fs::metadata(&path).await {
        Ok(metadata) => Some((metadata.modified()?, metadata.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("read official OAuth metadata"),
    };
    let mut cache = cache.lock().await;
    if let Some(cached) = cache.as_ref().filter(|cached| {
        cached.path == path && cached.modified == modified && cached.expires > Instant::now()
    }) {
        ensure_expected_account(
            cached
                .account
                .as_ref()
                .and_then(|account| account.to_str().ok()),
            expectation,
        )?;
        return Ok((cached.authorization.clone(), cached.account.clone()));
    }
    let read_path = path.clone();
    let mut document = tokio::task::spawn_blocking(move || read_document(&read_path))
        .await??
        .context("official OAuth login is missing; run providers add --preset openai")?;
    ensure_expected_account(document_account(&document), expectation)?;
    if needs_refresh(&document) {
        // Imported official sessions are read-only. Rotating their refresh token
        // independently can sign the official app out of its existing session.
        ensure!(
            path != crate::platform::oauth::codex_auth_path(),
            "local Codex OAuth access token expired; refresh the official session or run providers add --preset openai for independent renewal"
        );
        let lock_path = path.clone();
        let _refresh_lock =
            tokio::task::spawn_blocking(move || crate::platform::oauth::lock_oauth(&lock_path))
                .await??;
        let latest_path = path.clone();
        document = tokio::task::spawn_blocking(move || read_document(&latest_path))
            .await??
            .context("owned OAuth credentials disappeared during refresh")?;
        ensure_expected_account(document_account(&document), expectation)?;
        if needs_refresh(&document) {
            document = refresh_owned(document, &path).await?;
            ensure_expected_account(document_account(&document), expectation)?;
        }
    }
    let (authorization, account) = auth_pair(&document)?;
    *cache = Some(CachedOfficialAuth {
        path,
        modified,
        expires: Instant::now() + Duration::from_secs(30),
        authorization: authorization.clone(),
        account: account.clone(),
    });
    Ok((authorization, account))
}

/// Headers for an instance whose binding pinned `account_id`.
///
/// Reads exactly `path` (no main-to-external fallback) and refuses a login that
/// now belongs to another account, so a replaced file can never silently serve
/// a different account.
pub(crate) async fn headers_for_account(
    path: &Path,
    account_id: &str,
    cache: &Mutex<Option<CachedOfficialAuth>>,
) -> anyhow::Result<(HeaderValue, Option<HeaderValue>)> {
    headers_checked(path, AccountExpectation::Exact(account_id), cache).await
}

fn needs_refresh(document: &Value) -> bool {
    document
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .and_then(super::oauth::jwt_claims)
        .and_then(|claims| claims["exp"].as_i64())
        .is_some_and(|expiry| expiry <= chrono::Utc::now().timestamp() + 60)
}

async fn refresh_owned(mut document: Value, path: &Path) -> anyhow::Result<Value> {
    let refresh = document
        .pointer("/tokens/refresh_token")
        .and_then(Value::as_str)
        .context("expired official OAuth credentials have no refresh_token")?;
    let refreshed = super::oauth::token_request(
        "https://auth.openai.com/oauth/token",
        &[
            ("grant_type", "refresh_token"),
            ("client_id", super::oauth::OPENAI_CLIENT_ID),
            ("refresh_token", refresh),
        ],
    )
    .await?;
    ensure!(
        refreshed["access_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "OpenAI refresh response has no access_token"
    );
    for key in ["access_token", "refresh_token", "id_token"] {
        if refreshed.get(key).is_some() {
            document["tokens"][key] = refreshed[key].clone();
        }
    }
    document["last_refresh"] = json!(chrono::Utc::now().to_rfc3339());
    ensure_refreshed_account(&document)?;
    let owned = path.to_owned();
    let bytes = serde_json::to_vec(&document)?;
    tokio::task::spawn_blocking(move || crate::platform::oauth::save_oauth(&owned, &bytes))
        .await??;
    Ok(document)
}

/// Refuse to persist a refresh that rotated to another ChatGPT account.
///
/// A refresh response can name a different account than the file it was
/// requested for; the stored `/tokens/account_id` must agree with the claims of
/// the refreshed tokens, and the check happens before the file is written.
fn ensure_refreshed_account(document: &Value) -> anyhow::Result<()> {
    let expected = document
        .pointer("/tokens/account_id")
        .and_then(Value::as_str)
        .filter(|account| !account.is_empty());
    let Some(expected) = expected else {
        return Ok(());
    };
    for key in ["id_token", "access_token"] {
        let Some(claims) = document["tokens"][key]
            .as_str()
            .and_then(super::oauth::jwt_claims)
        else {
            continue;
        };
        let found = claims
            .pointer("/https://api.openai.com/auth/chatgpt_account_id")
            .and_then(Value::as_str)
            .filter(|account| !account.is_empty());
        if let Some(found) = found {
            ensure!(
                found == expected,
                "the refreshed ChatGPT login belongs to a different account; re-authorize the provider"
            );
        }
    }
    Ok(())
}

pub async fn fetch_resource(path: &Path, models: bool) -> anyhow::Result<Value> {
    let cache = Mutex::new(None);
    let (authorization, account) = headers(path, &cache).await?;
    fetch_with_headers(&official_client()?, authorization, account, models).await
}

/// Fetch models or quota for exactly the account a provider instance binds.
///
/// A bound instance reads its recorded credential source only, and refuses to
/// fall back to another login or to serve an unconfirmed account. A legacy
/// named account without a binding reads its own per-instance login exactly.
pub async fn fetch_openai_account_resource(
    definition: &crate::provider::ProviderDefinition,
    models: bool,
) -> anyhow::Result<Value> {
    fetch_openai_account_resource_with_client(&official_client()?, definition, models).await
}

pub(crate) fn official_client() -> anyhow::Result<reqwest::Client> {
    Ok(
        crate::platform::proxy::auto_proxy(reqwest::Client::builder())
            .redirect(reqwest::redirect::Policy::none())
            .build()?,
    )
}

pub(crate) async fn fetch_openai_account_resource_with_client(
    client: &reqwest::Client,
    definition: &crate::provider::ProviderDefinition,
    models: bool,
) -> anyhow::Result<Value> {
    let cache = Mutex::new(None);
    let (authorization, account) = match definition.oauth.as_ref() {
        Some(binding) => {
            let path = binding.path(&definition.id);
            match binding.account_id.as_deref() {
                Some(account_id) => headers_for_account(&path, account_id, &cache).await?,
                None => headers_unbound(&path, &cache).await?,
            }
        }
        None => {
            let path = crate::platform::oauth::account_oauth_path(&definition.id);
            headers_at(&path, &cache).await?
        }
    };
    fetch_with_headers(client, authorization, account, models).await
}

async fn fetch_with_headers(
    client: &reqwest::Client,
    authorization: HeaderValue,
    account: Option<HeaderValue>,
    models: bool,
) -> anyhow::Result<Value> {
    let endpoint = if models {
        models_url().await?
    } else {
        reqwest::Url::parse("https://chatgpt.com/backend-api/wham/usage")?
    };
    let mut request = client
        .get(endpoint)
        .header("authorization", authorization)
        .header("originator", "codex_cli_rs")
        .timeout(Duration::from_secs(20));
    if let Some(account) = account.as_ref() {
        request = request.header("chatgpt-account-id", account);
    }
    let limit = if models {
        MAX_CATALOG_BYTES
    } else {
        MAX_AUTH_BYTES
    };
    let mut response = request.send().await?;
    ensure!(
        response.status().is_success(),
        "official provider endpoint returned {}",
        response.status()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            (bytes.len() + chunk.len()) as u64 <= limit,
            "official provider response exceeds its size limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    let mut value: Value =
        serde_json::from_slice(&bytes).context("invalid official provider response JSON")?;
    if models && let Some(account) = account.as_ref().and_then(|account| account.to_str().ok()) {
        value["codex_mixin_account_id"] = json!(account);
    }
    Ok(value)
}

pub(crate) async fn models_url() -> anyhow::Result<reqwest::Url> {
    let mut url = reqwest::Url::parse("https://chatgpt.com/backend-api/codex/models")?;
    let version = local_codex_version().await?.context(
        "Cannot determine the Codex client version for official model discovery; install or update Codex CLI",
    )?;
    // Codex sends only the numeric components of its own version.
    url.query_pairs_mut()
        .append_pair("client_version", &version);
    Ok(url)
}

async fn local_codex_version() -> anyhow::Result<Option<String>> {
    {
        let cached = CODEX_VERSION_CACHE.lock().await;
        if let Some((version, refresh_after)) = cached.as_ref()
            && Instant::now() < *refresh_after
        {
            return Ok(version.clone());
        }
    }
    let version = tokio::task::spawn_blocking(|| -> anyhow::Result<Option<String>> {
        let pattern = regex::Regex::new(
            r"(?m)^codex-cli ([0-9]+\.[0-9]+\.[0-9]+)(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?(?:\s|$)",
        )?;
        let candidates = crate::platform::codex_cli_candidates()
            .into_iter()
            .chain(crate::platform::agent_cli::find_command("codex"));
        for path in candidates.filter(|path| path.is_file()) {
            match crate::platform::agent_cli::probe_version_output(&path, Duration::from_secs(5)) {
                Ok(output) => {
                    if let Some(captures) = pattern.captures(&output)
                        && let Some(version) = captures.get(1)
                    {
                        return Ok(Some(version.as_str().to_owned()));
                    }
                }
                Err(error) => tracing::debug!(error = %error, "Codex version probe failed"),
            }
        }
        Ok(None)
    })
    .await
    .context("join local Codex client version probe")??;
    *CODEX_VERSION_CACHE.lock().await =
        Some((version.clone(), Instant::now() + CODEX_VERSION_CACHE_TTL));
    Ok(version)
}
