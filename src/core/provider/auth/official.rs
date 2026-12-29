//! Official OAuth credentials shared by discovery, quota and inference.
use crate::error::ErrorReason;
use anyhow::{Context, ensure};
use reqwest::header::HeaderValue;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::Mutex;

const MAX_AUTH_BYTES: u64 = 1024 * 1024;
const MAX_CATALOG_BYTES: u64 = 8 * 1024 * 1024;
const REFRESH_WINDOW_SECONDS: i64 = 300;
const OFFICIAL_AUTH_CACHE_TTL: Duration = Duration::from_secs(30);
const CODEX_VERSION_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
type CodexVersionCache = Option<(Option<String>, Instant)>;
static CODEX_VERSION_CACHE: LazyLock<Mutex<CodexVersionCache>> = LazyLock::new(|| Mutex::new(None));
pub(crate) type OfficialAuthHeaders = (HeaderValue, Option<HeaderValue>);
pub(crate) struct CachedOfficialAuth {
    path: PathBuf,
    modified: (SystemTime, u64),
    expires: Instant,
    access_expires_at: Option<i64>,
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
    let mut document: Value =
        serde_json::from_slice(&bytes).context("invalid official OAuth credentials JSON")?;
    let Some(tokens) = document
        .get_mut("tokens")
        .filter(|tokens| !tokens.is_null())
    else {
        return Ok(None);
    };
    super::oauth::normalize_openai_workspace(tokens)?;
    Ok(Some(document))
}

pub fn available(path: &Path) -> anyhow::Result<bool> {
    available_at(&effective_path(path))
}

pub fn account_id(path: &Path) -> anyhow::Result<Option<String>> {
    account_id_at(&effective_path(path))
}

fn access_token(document: &Value) -> Option<&str> {
    document
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
}

/// A single read keeps a concurrent Codex switch from mixing the previous
/// login's identity with the new login's token availability.
pub(in super::super) struct BindingLogin {
    pub(in super::super) account_id: Option<String>,
    pub(in super::super) expired: bool,
    pub(in super::super) has_refresh_token: bool,
}

pub(in super::super) fn binding_login_at(path: &Path) -> anyhow::Result<Option<BindingLogin>> {
    let Some(document) = read_document(path)? else {
        return Ok(None);
    };
    if access_token(&document).is_none() {
        return Ok(None);
    }
    Ok(Some(BindingLogin {
        account_id: document_account(&document),
        expired: expires_within(access_expiry(&document), 0),
        has_refresh_token: refresh_token(&document).is_some(),
    }))
}

/// Non-secret metadata observed from a local ChatGPT OAuth credential file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OfficialLoginMetadata {
    pub(crate) account_id: Option<String>,
    pub(crate) plan_type: Option<String>,
    pub(crate) email: Option<String>,
}

/// Return a non-secret fingerprint of the active ChatGPT OAuth login at `path`
/// (`Ok(None)` when absent or API-key-only; `Err` on unreadable file / Keychain
/// error). Covers account-less workspace logins and access-token refreshes.
pub(crate) fn login_fingerprint_at(path: &Path) -> anyhow::Result<Option<String>> {
    let Some(document) = read_document(path)? else {
        return Ok(None);
    };
    let Some(access_token) = access_token(&document) else {
        return Ok(None);
    };
    let account_id = document_account(&document).unwrap_or_default();
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(account_id.as_bytes());
    ctx.update(&[0]);
    ctx.update(access_token.as_bytes());
    let digest = ctx.finish();
    let hex: String = digest.as_ref()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(Some(hex))
}

/// Inspect non-secret metadata of an active ChatGPT OAuth login at `path`.
///
/// Returns `Ok(None)` when no ChatGPT OAuth login exists (missing file,
/// API-key-only file, or empty `access_token`).
pub(crate) fn login_metadata_at(path: &Path) -> anyhow::Result<Option<OfficialLoginMetadata>> {
    let Some(document) = read_document(path)? else {
        return Ok(None);
    };
    if access_token(&document).is_none() {
        return Ok(None);
    }
    let account_id = document_account(&document);
    let tokens = &document["tokens"];
    let plan_type = ["access_token", "id_token"].into_iter().find_map(|key| {
        let claims = super::oauth::decode_jwt_payload(tokens[key].as_str()?)?;
        super::oauth::plan_type_from_claims(&claims).map(str::to_owned)
    });
    let email = ["id_token", "access_token"].into_iter().find_map(|key| {
        let claims = super::oauth::decode_jwt_payload(tokens[key].as_str()?)?;
        super::oauth::email_from_claims(&claims).map(str::to_owned)
    });
    Ok(Some(OfficialLoginMetadata {
        account_id,
        plan_type,
        email,
    }))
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
    Ok(document_account(&document))
}

/// Whether exactly `path` holds a usable login. See [`account_id_at`].
pub fn available_at(path: &Path) -> anyhow::Result<bool> {
    let Some(document) = read_document(path)? else {
        return Ok(false);
    };
    Ok(access_token(&document).is_some())
}

fn auth_pair(document: &Value) -> anyhow::Result<OfficialAuthHeaders> {
    let token = access_token(document).ok_or_else(|| {
        ErrorReason::LoginRequired.error("official OAuth access_token is missing")
    })?;
    let account = document_account(document)
        .as_deref()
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
    headers_checked(path.to_owned(), AccountExpectation::Any, cache, false)
        .await
        .map(|(headers, _)| headers)
}

/// Read authorization headers from exactly `path`, reporting whether the result
/// came from the in-memory cache so callers can decide whether to force a single
/// re-read on token mismatch.
pub(crate) async fn headers_at_cached(
    path: &Path,
    cache: &Mutex<Option<CachedOfficialAuth>>,
    bypass_cache: bool,
) -> anyhow::Result<(OfficialAuthHeaders, bool)> {
    headers_checked(
        path.to_owned(),
        AccountExpectation::Any,
        cache,
        bypass_cache,
    )
    .await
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
    headers_checked(path.to_owned(), AccountExpectation::None, cache, false)
        .await
        .map(|(headers, _)| headers)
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
        Some(_) => anyhow::bail!(ErrorReason::LoginRequired.error(
            "the provider login belongs to a different ChatGPT account; re-authorize the provider"
        )),
        None => anyhow::bail!(ErrorReason::LoginRequired.error(
            "the provider login does not name the bound ChatGPT account; re-authorize the provider"
        )),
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
            Some(_) => anyhow::bail!(ErrorReason::LoginRequired.error(
                "the provider login now names a ChatGPT account; re-authorize the provider"
            )),
        },
    }
}

fn document_account(document: &Value) -> Option<String> {
    document
        .pointer("/tokens/account_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn token_account(token: &Value) -> Option<String> {
    let claims = super::oauth::decode_jwt_payload(token.as_str()?)?;
    super::oauth::account_id_from_claims(&claims).map(str::to_owned)
}

async fn read_owned_document(path: &Path) -> anyhow::Result<Option<Value>> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || read_document(&path))
        .await
        .context("join official OAuth credentials read")?
}

async fn headers_checked(
    path: PathBuf,
    expectation: AccountExpectation<'_>,
    cache: &Mutex<Option<CachedOfficialAuth>>,
    bypass_cache: bool,
) -> anyhow::Result<(OfficialAuthHeaders, bool)> {
    let modified = match tokio::fs::metadata(&path).await {
        Ok(metadata) => Some((metadata.modified()?, metadata.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("read official OAuth metadata"),
    };
    let mut cache = cache.lock().await;
    // Keychain-backed logins have no file metadata (`modified == None`), so
    // skip the 30-second cache there to reflect Codex account switches immediately.
    if !bypass_cache
        && let Some(file_modified) = modified
        && let Some(cached) = cache.as_ref().filter(|cached| {
            cached.path == path
                && cached.modified == file_modified
                && cached.expires > Instant::now()
                && !expires_within(cached.access_expires_at, 0)
        })
    {
        ensure_expected_account(
            cached
                .account
                .as_ref()
                .and_then(|account| account.to_str().ok()),
            expectation,
        )?;
        return Ok(((cached.authorization.clone(), cached.account.clone()), true));
    }
    let mut document = read_owned_document(&path).await?.ok_or_else(|| {
        ErrorReason::LoginRequired
            .error("OpenAI OAuth login is missing; run providers reauthorize <provider-id>")
    })?;
    ensure_expected_account(document_account(&document).as_deref(), expectation)?;
    // The renewal window must not shorten the lifetime of an access-only
    // login. External Codex credentials stay read-only even if renewable.
    let mut access_expires_at = access_expiry(&document);
    let external = path == crate::platform::oauth::codex_auth_path();
    if !external
        && refresh_token(&document).is_some()
        && expires_within(access_expires_at, REFRESH_WINDOW_SECONDS)
    {
        document = refresh_owned(
            document,
            &path,
            &official_client()?,
            RefreshReason::Expiring,
        )
        .await?;
        ensure_expected_account(document_account(&document).as_deref(), expectation)?;
        access_expires_at = access_expiry(&document);
    }
    if expires_within(access_expires_at, 0) {
        if external {
            anyhow::bail!(ErrorReason::LoginRequired.error(
                "Local Codex OAuth access token expired. Sign back into this account in Codex or run `codex-mixin --no-tui providers list` for its reauthorization command.",
            ));
        }
        anyhow::bail!(ErrorReason::LoginRequired.error(
            "OpenAI OAuth access token expired. Run `codex-mixin --no-tui providers list` for the command to reauthorize this account.",
        ));
    }
    let (authorization, account) = auth_pair(&document)?;
    *cache = modified.map(|file_modified| CachedOfficialAuth {
        path,
        modified: file_modified,
        expires: Instant::now() + OFFICIAL_AUTH_CACHE_TTL,
        access_expires_at,
        authorization: authorization.clone(),
        account: account.clone(),
    });
    Ok(((authorization, account), false))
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
    headers_checked(
        path.to_owned(),
        AccountExpectation::Exact(account_id),
        cache,
        false,
    )
    .await
    .map(|(headers, _)| headers)
}

fn access_expiry(document: &Value) -> Option<i64> {
    access_token(document)
        .and_then(super::oauth::decode_jwt_payload)
        .and_then(|claims| claims["exp"].as_i64())
}

fn expires_within(expiry: Option<i64>, seconds: i64) -> bool {
    expiry.is_some_and(|expiry| expiry <= chrono::Utc::now().timestamp() + seconds)
}

#[derive(Clone, Copy)]
enum RefreshReason {
    Expiring,
    UnauthorizedRecovery,
}

impl RefreshReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Expiring => "proactive_refresh",
            Self::UnauthorizedRecovery => "unauthorized_recovery",
        }
    }
}

/// Force a token refresh for a Mixin-owned login after an upstream 401.
pub(crate) async fn force_refresh_official_headers(
    path: &Path,
    client: &reqwest::Client,
) -> anyhow::Result<Option<OfficialAuthHeaders>> {
    force_refresh_checked(path, client, AccountExpectation::Any).await
}

/// Force a refresh while holding the provider's original account expectation.
pub(crate) async fn force_refresh_official_headers_for_binding(
    path: &Path,
    client: &reqwest::Client,
    expected_account: Option<&str>,
) -> anyhow::Result<Option<OfficialAuthHeaders>> {
    let expectation = expected_account.map_or(AccountExpectation::None, AccountExpectation::Exact);
    force_refresh_checked(path, client, expectation).await
}

async fn force_refresh_checked(
    path: &Path,
    client: &reqwest::Client,
    expectation: AccountExpectation<'_>,
) -> anyhow::Result<Option<OfficialAuthHeaders>> {
    if path == crate::platform::oauth::codex_auth_path() {
        return Ok(None);
    }
    let Some(document) = read_owned_document(path).await? else {
        return Ok(None);
    };
    ensure_expected_account(document_account(&document).as_deref(), expectation)?;
    let refreshed =
        refresh_owned(document, path, client, RefreshReason::UnauthorizedRecovery).await?;
    ensure_expected_account(document_account(&refreshed).as_deref(), expectation)?;
    auth_pair(&refreshed).map(Some)
}

fn refresh_token(document: &Value) -> Option<&str> {
    document
        .pointer("/tokens/refresh_token")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
}

async fn refresh_owned(
    original: Value,
    path: &Path,
    client: &reqwest::Client,
    reason: RefreshReason,
) -> anyhow::Result<Value> {
    let path = path.to_owned();
    let client = client.clone();
    // The refresh and its file lock must outlive the triggering request.
    tokio::spawn(async move {
        let lock_path = path.clone();
        let lock =
            tokio::task::spawn_blocking(move || crate::platform::oauth::lock_oauth(&lock_path))
                .await??;
        let mut document = read_owned_document(&path)
            .await?
            .context("owned OAuth credentials disappeared during refresh")?;
        let expected = document_account(&original);
        ensure!(
            document_account(&document) == expected,
            ErrorReason::LoginRequired.error(
                "the ChatGPT login changed accounts during refresh; re-authorize the provider"
            )
        );
        if refresh_token(&original) != refresh_token(&document)
            || original["tokens"]["access_token"] != document["tokens"]["access_token"]
        {
            return Ok(document);
        }
        let refresh = refresh_token(&document)
            .ok_or_else(|| {
                ErrorReason::LoginRequired.error(
                    "official OAuth credentials have no refresh_token; re-authorize the provider",
                )
            })?
            .to_owned();
        let refreshed = request_refresh(&client, &refresh, reason).await?;
        ensure_refreshed_account(expected.as_deref(), &refreshed)?;
        for key in ["access_token", "refresh_token", "id_token"] {
            if let Some(token) = refreshed[key].as_str().filter(|token| !token.is_empty()) {
                document["tokens"][key] = json!(token);
            }
        }
        if let Some(account) = expected {
            document["tokens"]["account_id"] = json!(account);
        }
        // Refresh may only replace the bearer, leaving the previous ID token.
        super::oauth::normalize_openai_workspace(&mut document["tokens"])?;
        document["last_refresh"] = json!(chrono::Utc::now().to_rfc3339());
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let latest = read_document(&path)?
                .context("owned OAuth credentials disappeared during refresh")?;
            if refresh_token(&latest) != Some(refresh.as_str()) {
                return Ok(latest);
            }
            crate::platform::oauth::save_oauth(&path, &serde_json::to_vec(&document)?)?;
            Ok(document)
        })
        .await
        .context("join official OAuth credentials update")?
    })
    .await
    .context("join official OAuth refresh")?
}

async fn request_refresh(
    client: &reqwest::Client,
    refresh: &str,
    reason: RefreshReason,
) -> anyhow::Result<Value> {
    let request = client
        .post(super::oauth::OPENAI_TOKEN_URL)
        .timeout(Duration::from_secs(20))
        .json(&json!({
            "client_id": super::oauth::OPENAI_CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": refresh,
            "refresh_reason": reason.as_str(),
        }));
    let response = super::oauth::openai_oauth_request(request).send().await?;
    let status = response.status();
    let body = super::oauth::oauth_response_body(response).await?;
    if !status.is_success() {
        let detail = std::str::from_utf8(&body)
            .ok()
            .and_then(super::oauth::extract_oauth_error);
        let detail = detail.as_deref().unwrap_or("no error details");
        let reauthorize = [
            "invalid_grant",
            "refresh_token_reused",
            "refresh_token_invalidated",
            "refresh_token_expired",
        ];
        if reauthorize.iter().any(|code| detail.contains(code)) {
            anyhow::bail!(ErrorReason::LoginRequired.error(format!(
                "OpenAI refresh requires re-authentication ({status}): {detail}"
            )));
        }
        anyhow::bail!(ErrorReason::from_status(status).error(format!(
            "OpenAI refresh endpoint returned {status}: {detail}"
        )));
    }
    let refreshed: Value =
        serde_json::from_slice(&body).context("invalid OpenAI refresh response")?;
    ensure!(
        refreshed["access_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "OpenAI refresh response has no access_token"
    );
    Ok(refreshed)
}

/// Refuse to persist a refresh that rotated to another ChatGPT account.
///
/// A refresh response can name a different account than the file it was
/// requested for; the stored `/tokens/account_id` must agree with the claims of
/// the refreshed tokens, and the check happens before the file is written.
fn ensure_refreshed_account(expected: Option<&str>, refreshed: &Value) -> anyhow::Result<()> {
    for account in ["id_token", "access_token"]
        .into_iter()
        .filter_map(|key| token_account(&refreshed[key]))
    {
        match expected {
            None => {
                anyhow::bail!("refreshed OpenAI token unexpectedly introduced a ChatGPT account_id")
            }
            Some(expected) => ensure!(
                account == expected,
                ErrorReason::LoginRequired.error(
                    "the refreshed ChatGPT login belongs to a different account; re-authorize the provider",
                )
            ),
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

pub(crate) fn fetch_openai_account_resource_with_client<'a>(
    client: &'a reqwest::Client,
    definition: &'a crate::provider::ProviderDefinition,
    models: bool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<Value>> + Send + 'a>> {
    Box::pin(async move {
        let (authorization, account) = {
            let cache: Mutex<Option<CachedOfficialAuth>> = Mutex::new(None);
            match definition.oauth.as_ref() {
                Some(binding) => {
                    let path = binding.path(&definition.id);
                    match binding.account_id.as_deref() {
                        Some(account_id) => {
                            headers_checked(
                                path,
                                AccountExpectation::Exact(account_id),
                                &cache,
                                false,
                            )
                            .await?
                            .0
                        }
                        None => {
                            headers_checked(path, AccountExpectation::None, &cache, false)
                                .await?
                                .0
                        }
                    }
                }
                None => {
                    let path = crate::platform::oauth::account_oauth_path(&definition.id);
                    headers_checked(path, AccountExpectation::Any, &cache, false)
                        .await?
                        .0
                }
            }
        };
        fetch_with_headers(client, authorization, account, models).await
    })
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
        ErrorReason::from_status(response.status()).error(format!(
            "official provider endpoint returned {}",
            response.status()
        ))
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
