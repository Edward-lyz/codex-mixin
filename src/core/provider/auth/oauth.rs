//! Browser OAuth with PKCE, bounded callback lifetime and private owned storage.
use crate::error::ErrorReason;
use anyhow::{Context, ensure};
use axum::{
    Router,
    extract::{Query, State},
    http::StatusCode,
    response::Html,
    routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::IsTerminal;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(super) const OPENAI_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub(crate) const OPENAI_ORIGINATOR: &str = "codex_cli_rs";
pub(super) const OPENAI_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const OAUTH_LOGIN_TIMEOUT_SECONDS: u64 = 120;
const MAX_TOKEN_BYTES: usize = 64 * 1024;
const OPENAI_PORT: u16 = 1455;
const OPENAI_DEVICE_URL: &str = "https://auth.openai.com/codex/device";

pub(crate) struct OAuthCallbackParams {
    pub code: String,
    pub client_id: Option<String>,
}

type CallbackReply = tokio::sync::oneshot::Sender<anyhow::Result<OAuthCallbackParams>>;

struct CallbackState {
    state: String,
    sender: Mutex<Option<CallbackReply>>,
}
struct CallbackServer(tokio::task::JoinHandle<std::io::Result<()>>);
impl Drop for CallbackServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn callback(
    State(state): State<Arc<CallbackState>>,
    Query(query): Query<HashMap<String, String>>,
) -> (StatusCode, Html<&'static str>) {
    if query.get("state") != Some(&state.state) {
        return (
            StatusCode::BAD_REQUEST,
            Html("<!doctype html><title>Invalid OAuth state</title><p>Invalid OAuth state.</p>"),
        );
    }
    if !query.contains_key("error")
        && !query.contains_key("error_description")
        && query.get("code").is_none_or(String::is_empty)
    {
        return (
            StatusCode::BAD_REQUEST,
            Html("<!doctype html><title>Missing code</title><p>Authorization code is missing.</p>"),
        );
    }
    let response = callback_params(query, &state.state);
    let reply = if response.is_ok() {
        (
            StatusCode::OK,
            Html(
                "<!doctype html><title>Authorization received</title><p>Authorization received. Return to Codex Mixin to see whether the account was saved.</p>",
            ),
        )
    } else {
        (
            StatusCode::BAD_REQUEST,
            Html(
                "<!doctype html><title>Authorization denied</title><p>OAuth authorization was denied. Return to Codex Mixin.</p>",
            ),
        )
    };
    send_callback(&state, response);
    reply
}

async fn cancel_callback(State(state): State<Arc<CallbackState>>) -> &'static str {
    send_callback(&state, Err(anyhow::anyhow!("OAuth login cancelled")));
    "cancelled"
}

fn send_callback(state: &CallbackState, response: anyhow::Result<OAuthCallbackParams>) {
    if let Ok(mut sender) = state.sender.lock()
        && let Some(sender) = sender.take()
    {
        let _ = sender.send(response);
    }
}

fn callback_params(
    mut fields: HashMap<String, String>,
    expected_state: &str,
) -> anyhow::Result<OAuthCallbackParams> {
    let state = fields.remove("state");
    ensure!(
        state.as_deref().is_none_or(|state| state == expected_state),
        "Invalid OAuth state"
    );
    let error = fields.get("error");
    let description = fields.get("error_description");
    if let Some(error) =
        format_oauth_error(error.map(String::as_str), description.map(String::as_str))
    {
        anyhow::bail!("OAuth authorization was denied: {error}");
    }
    ensure!(
        error.is_none() && description.is_none(),
        "OAuth authorization was denied"
    );
    let code = fields
        .remove("code")
        .filter(|code| !code.is_empty())
        .context("Authorization code is missing")?;
    Ok(OAuthCallbackParams {
        code,
        client_id: fields.remove("client_id"),
    })
}

pub(crate) fn parse_pasted_callback(
    input: &str,
    expected_state: &str,
) -> anyhow::Result<OAuthCallbackParams> {
    let input = input.trim();
    ensure!(!input.is_empty(), "Authorization code is missing");
    if input.contains("://") {
        let url = url::Url::parse(input).context("Invalid OAuth callback URL")?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "Invalid OAuth callback URL scheme"
        );
        return callback_params(url.query_pairs().into_owned().collect(), expected_state);
    }
    let query = input.strip_prefix('?').unwrap_or(input);
    if input.starts_with('?')
        || query.split('&').any(|field| {
            field.split_once('=').is_some_and(|(name, _)| {
                matches!(
                    name,
                    "code" | "state" | "client_id" | "error" | "error_description"
                )
            })
        })
    {
        let fields = url::form_urlencoded::parse(query.as_bytes()).into_owned();
        return callback_params(fields.collect(), expected_state);
    }
    ensure!(
        !input.chars().any(char::is_whitespace),
        "Invalid OAuth authorization code"
    );
    Ok(OAuthCallbackParams {
        code: input.to_owned(),
        client_id: None,
    })
}

pub(crate) async fn receive_oauth_callback(
    listener: Option<tokio::net::TcpListener>,
    expected_state: &str,
    timeout: Duration,
    allow_paste: bool,
) -> anyhow::Result<OAuthCallbackParams> {
    let interactive = allow_paste && std::io::stdin().is_terminal();
    ensure!(
        listener.is_some() || interactive,
        "OAuth callback port is unavailable and no interactive terminal is attached for pasting a callback"
    );
    let has_listener = listener.is_some();
    tokio::select! {
        result = receive_http_callback(listener, expected_state) => result,
        result = receive_pasted_callback(interactive, expected_state, has_listener) => result,
        _ = tokio::time::sleep(timeout) => anyhow::bail!(ErrorReason::Timeout.error("OAuth callback timed out")),
    }
}

async fn receive_http_callback(
    listener: Option<tokio::net::TcpListener>,
    expected_state: &str,
) -> anyhow::Result<OAuthCallbackParams> {
    let Some(listener) = listener else {
        return std::future::pending().await;
    };
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let (shutdown, stopping) = tokio::sync::oneshot::channel();
    let app = Router::new()
        .route("/", get(callback))
        .route("/auth/callback", get(callback))
        .route("/oauth-callback", get(callback))
        .route("/oauth2callback", get(callback))
        .route("/callback", get(callback))
        .route("/cancel", get(cancel_callback))
        .with_state(Arc::new(CallbackState {
            state: expected_state.to_owned(),
            sender: Mutex::new(Some(sender)),
        }));
    let mut server = CallbackServer(tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopping.await;
            })
            .await
    }));
    tokio::select! {
        result = receiver => {
            let _ = shutdown.send(());
            // Give the callback or cancellation response time to reach the client.
            let _ = tokio::time::timeout(Duration::from_millis(250), &mut server.0).await;
            result.context("OAuth callback server stopped")?
        }
        result = &mut server.0 => {
            result.context("join OAuth callback server")??;
            anyhow::bail!("OAuth callback server stopped");
        }
    }
}

async fn receive_pasted_callback(
    interactive: bool,
    expected_state: &str,
    has_listener: bool,
) -> anyhow::Result<OAuthCallbackParams> {
    if !interactive {
        return std::future::pending().await;
    }
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let state = expected_state.to_owned();
    // A terminal read cannot be aborted. A native thread keeps it from
    // preventing Tokio shutdown when the HTTP callback finishes first.
    std::thread::Builder::new()
        .name("oauth-paste".to_owned())
        .spawn(move || {
            while !sender.is_closed() {
                let mut line = String::new();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) => break,
                    Err(error) => {
                        tracing::debug!(%error, "OAuth terminal input failed");
                        break;
                    }
                    Ok(_) => {}
                }
                match parse_pasted_callback(&line, &state) {
                    Ok(callback) => {
                        let _ = sender.send(callback);
                        break;
                    }
                    Err(error) => tracing::debug!(%error, "OAuth pasted callback was rejected"),
                }
            }
        })
        .context("start the OAuth terminal reader")?;
    match receiver.await {
        Ok(callback) => Ok(callback),
        Err(_) if has_listener => std::future::pending().await,
        Err(_) => anyhow::bail!("Interactive terminal closed before an OAuth callback was pasted"),
    }
}

/// Credentials from a completed browser login, not written anywhere yet.
///
/// The control plane validates the account (duplicate, swapped, conflicting
/// binding) before saving, so a rejected login can never overwrite the
/// credentials that are in use.
pub(crate) struct OAuthLoginCandidate {
    document: Value,
}

impl OAuthLoginCandidate {
    pub(crate) fn account_id(&self) -> Option<&str> {
        self.document
            .pointer("/tokens/account_id")
            .and_then(Value::as_str)
    }

    /// Credential bytes for publishing the login and its binding atomically.
    pub(crate) fn bytes(&self) -> anyhow::Result<Vec<u8>> {
        serde_json::to_vec(&self.document).context("serialize OAuth credentials")
    }
}

pub(crate) async fn login_candidate(
    provider: &str,
    timeout_seconds: u64,
    show_url: impl Fn(&str),
) -> anyhow::Result<OAuthLoginCandidate> {
    ensure!(
        (1..=600).contains(&timeout_seconds),
        "OAuth timeout must be between 1 and 600 seconds"
    );
    let mut shutdown = crate::platform::ShutdownSignal::install()?;
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(timeout_seconds), login_candidate_inner(provider, Duration::from_secs(timeout_seconds), show_url)) => {
            result.context("OAuth login timed out; refresh to check any completed steps")?
        }
        _ = shutdown.recv() => anyhow::bail!("OAuth login cancelled"),
    }
}

async fn login_candidate_inner(
    provider: &str,
    timeout: Duration,
    show_url: impl Fn(&str),
) -> anyhow::Result<OAuthLoginCandidate> {
    let google = provider == "agy";
    ensure!(
        google || provider == "official",
        "OAuth login requires agy or official"
    );
    let (client_id, secret) = if google {
        let (id, secret) = super::agy::oauth_client()?;
        (id, Some(secret))
    } else {
        (OPENAI_CLIENT_ID.to_owned(), None)
    };
    let (listener, port) = bind_login_callback(google).await?;
    let route = if google {
        "/oauth-callback"
    } else {
        "/auth/callback"
    };
    let redirect = format!("http://localhost:{port}{route}");
    let (verifier, challenge) = pkce_pair();
    let state = random_base64url(32);
    ensure!(
        !verifier.is_empty() && !state.is_empty(),
        "OAuth random generation failed"
    );
    let url = authorize_url(google, &client_id, &redirect, &challenge, &state)?;
    show_url(url.as_str());
    let _browser = tokio::task::spawn_blocking(move || open_browser_best_effort(url.as_str()));
    let code = receive_oauth_callback(listener, &state, timeout, true)
        .await?
        .code;
    let mut fields = vec![
        ("grant_type", "authorization_code"),
        ("client_id", client_id.as_str()),
        ("code", code.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("code_verifier", verifier.as_str()),
    ];
    let endpoint = if let Some(secret) = secret.as_deref() {
        fields.push(("client_secret", secret));
        "https://oauth2.googleapis.com/token"
    } else {
        OPENAI_TOKEN_URL
    };
    let tokens = token_request(endpoint, &fields).await?;
    let document = login_document(provider, tokens)?;
    Ok(OAuthLoginCandidate { document })
}

async fn bind_login_callback(
    google: bool,
) -> anyhow::Result<(Option<tokio::net::TcpListener>, u16)> {
    let port = if google { 0 } else { OPENAI_PORT };
    let address = (std::net::Ipv4Addr::LOCALHOST, port);
    let error = match tokio::net::TcpListener::bind(address).await {
        Ok(listener) => {
            let port = listener.local_addr()?.port();
            return Ok((Some(listener), port));
        }
        Err(error) => error,
    };
    if !google {
        if let Ok(client) = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(500))
            .build()
        {
            let _ = client
                .get(format!("http://127.0.0.1:{port}/cancel"))
                .send()
                .await;
        }
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if let Ok(listener) = tokio::net::TcpListener::bind(address).await {
                return Ok((Some(listener), port));
            }
        }
    }
    if std::io::stdin().is_terminal() {
        tracing::debug!(%error, "OAuth callback listener is unavailable; paste the callback URL");
        return Ok((None, if google { OPENAI_PORT } else { port }));
    }
    Err(error).context("bind OAuth loopback callback")
}

fn authorize_url(
    google: bool,
    client_id: &str,
    redirect: &str,
    challenge: &str,
    state: &str,
) -> anyhow::Result<url::Url> {
    let mut url = url::Url::parse(if google {
        "https://accounts.google.com/o/oauth2/v2/auth"
    } else {
        "https://auth.openai.com/oauth/authorize"
    })?;
    let scope = if google {
        "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email"
    } else {
        "openid profile email offline_access api.connectors.read api.connectors.invoke"
    };
    url.query_pairs_mut().extend_pairs([
        ("client_id", client_id),
        ("response_type", "code"),
        ("redirect_uri", redirect),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
        ("scope", scope),
    ]);
    if google {
        url.query_pairs_mut()
            .extend_pairs([("access_type", "offline"), ("prompt", "consent")]);
    } else {
        url.query_pairs_mut().extend_pairs([
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", OPENAI_ORIGINATOR),
        ]);
    }
    Ok(url)
}

pub(crate) fn open_browser_best_effort(url: &str) {
    if let Err(error) = crate::platform::oauth::open_oauth_url(url) {
        tracing::debug!(%error, "OAuth browser could not be opened; use the displayed URL");
    }
}

pub(crate) fn random_base64url(len: usize) -> String {
    let mut bytes = vec![0; len];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        tracing::error!("OAuth random generation failed");
        return String::new();
    }
    URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn pkce_pair() -> (String, String) {
    let verifier = random_base64url(48);
    let challenge = URL_SAFE_NO_PAD.encode(ring::digest::digest(
        &ring::digest::SHA256,
        verifier.as_bytes(),
    ));
    (verifier, challenge)
}

pub(crate) fn openai_oauth_user_agent() -> String {
    format!("codex_cli_rs/{}", env!("CARGO_PKG_VERSION"))
}

pub(super) fn openai_oauth_request(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request
        .header("originator", OPENAI_ORIGINATOR)
        .header(reqwest::header::USER_AGENT, openai_oauth_user_agent())
        .header(reqwest::header::ACCEPT, "application/json")
}

pub(crate) async fn login_openai_device<F>(
    timeout: Duration,
    on_prompt: F,
) -> anyhow::Result<OAuthLoginCandidate>
where
    F: FnOnce(&str, &str),
{
    let document = tokio::time::timeout(timeout, openai_device_document(on_prompt))
        .await
        .context("OpenAI device login timed out")??;
    Ok(OAuthLoginCandidate { document })
}

async fn openai_device_document(on_prompt: impl FnOnce(&str, &str)) -> anyhow::Result<Value> {
    let client = super::official::official_client()?;
    let request = client
        .post("https://auth.openai.com/api/accounts/deviceauth/usercode")
        .timeout(Duration::from_secs(20))
        .json(&json!({"client_id": OPENAI_CLIENT_ID}));
    let device = read_oauth_json(openai_oauth_request(request).send().await?).await?;
    let auth_id = device["device_auth_id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .context("OpenAI device login response is missing device_auth_id")?;
    let user_code = device["user_code"]
        .as_str()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            device["usercode"]
                .as_str()
                .filter(|value| !value.is_empty())
        })
        .context("OpenAI device login response is missing user_code")?;
    let interval = device["interval"]
        .as_i64()
        .or_else(|| device["interval"].as_str()?.trim().parse().ok())
        .unwrap_or(5)
        .clamp(1, 30);
    on_prompt(OPENAI_DEVICE_URL, user_code);
    let _browser = tokio::task::spawn_blocking(|| open_browser_best_effort(OPENAI_DEVICE_URL));
    let grant = poll_openai_device(
        &client,
        auth_id,
        user_code,
        Duration::from_secs(interval as u64),
    )
    .await?;
    let code = grant["authorization_code"]
        .as_str()
        .filter(|value| !value.is_empty())
        .context("OpenAI device login response is missing authorization_code")?;
    let verifier = grant["code_verifier"]
        .as_str()
        .filter(|value| !value.is_empty())
        .context("OpenAI device login response is missing code_verifier")?;
    let tokens = token_request(
        OPENAI_TOKEN_URL,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            (
                "redirect_uri",
                "https://auth.openai.com/deviceauth/callback",
            ),
            ("client_id", OPENAI_CLIENT_ID),
            ("code_verifier", verifier),
        ],
    )
    .await?;
    login_document("official", tokens)
}

async fn poll_openai_device(
    client: &reqwest::Client,
    auth_id: &str,
    user_code: &str,
    interval: Duration,
) -> anyhow::Result<Value> {
    let body = json!({"device_auth_id": auth_id, "user_code": user_code});
    loop {
        tokio::time::sleep(interval).await;
        let request = client
            .post("https://auth.openai.com/api/accounts/deviceauth/token")
            .timeout(Duration::from_secs(20))
            .json(&body);
        let response = openai_oauth_request(request).send().await?;
        if matches!(
            response.status(),
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ) {
            continue;
        }
        return read_oauth_json(response).await;
    }
}

async fn token_request(endpoint: &str, fields: &[(&str, &str)]) -> anyhow::Result<Value> {
    let request = super::official::official_client()?
        .post(endpoint)
        .timeout(Duration::from_secs(20))
        .form(fields);
    let request = if endpoint == OPENAI_TOKEN_URL {
        openai_oauth_request(request)
    } else {
        request
    };
    read_oauth_json(request.send().await?).await
}

pub(super) async fn oauth_response_body(
    mut response: reqwest::Response,
) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_TOKEN_BYTES,
            "OAuth token response exceeds its size limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn read_oauth_json(response: reqwest::Response) -> anyhow::Result<Value> {
    let status = response.status();
    let bytes = oauth_response_body(response).await?;
    if !status.is_success() {
        let detail = std::str::from_utf8(&bytes)
            .ok()
            .and_then(extract_oauth_error);
        anyhow::bail!(ErrorReason::from_status(status).error(format!(
            "OAuth token endpoint returned {status}: {}",
            detail.as_deref().unwrap_or("no error details")
        )));
    }
    serde_json::from_slice(&bytes).context("invalid OAuth token response")
}

pub(crate) fn extract_oauth_error(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let error = value["error"]
        .as_str()
        .or_else(|| value["error"]["code"].as_str());
    let description = [
        value["error_description"].as_str(),
        value["error"]["message"].as_str(),
        value["detail"].as_str(),
        value["message"].as_str(),
    ]
    .into_iter()
    .flatten()
    .find(|text| !text.trim().is_empty());
    format_oauth_error(error, description)
}

fn format_oauth_error(error: Option<&str>, description: Option<&str>) -> Option<String> {
    match (
        error.filter(|text| !text.trim().is_empty()),
        description.filter(|text| !text.trim().is_empty()),
    ) {
        (Some(error), Some(description)) if error != description => {
            Some(format!("{error}: {description}"))
        }
        (Some(text), _) | (_, Some(text)) => Some(text.to_owned()),
        _ => None,
    }
}

pub(crate) fn decode_jwt_payload(token: &str) -> Option<Value> {
    let bytes = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(super) fn login_document(provider: &str, mut tokens: Value) -> anyhow::Result<Value> {
    ensure!(
        tokens["access_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "OAuth response is missing access_token"
    );
    ensure!(
        tokens["refresh_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "OAuth response is missing refresh_token"
    );
    if provider == "agy" {
        let seconds = tokens["expires_in"]
            .as_i64()
            .filter(|seconds| *seconds > 0)
            .context("OAuth response is missing expiry")?;
        tokens["expiry"] = json!(
            chrono::Utc::now()
                .checked_add_signed(
                    chrono::Duration::try_seconds(seconds)
                        .context("invalid OAuth expiry duration")?
                )
                .context("OAuth expiry is out of range")?
                .to_rfc3339()
        );
        return Ok(json!({"auth_method":"consumer","token":tokens}));
    }
    // Workspace (ChatGPT Business) logins can omit the account claim; the
    // upstream Codex CLI treats it as optional and then sends no
    // chatgpt-account-id header.
    normalize_openai_workspace(&mut tokens)?;
    if tokens["account_id"].as_str().is_none_or(str::is_empty) {
        tracing::warn!(
            "OpenAI OAuth response names no ChatGPT account; sending requests without chatgpt-account-id"
        );
    }
    Ok(
        json!({"auth_mode":"chatgpt","tokens":tokens,"last_refresh":chrono::Utc::now().to_rfc3339()}),
    )
}

/// Resolve the account for a new login or an in-memory copy of a saved one.
/// A workspace header cannot override a different workspace on the bearer.
/// Claims can reject a conflict, never authenticate the request on their own.
pub(super) fn normalize_openai_workspace(tokens: &mut Value) -> anyhow::Result<()> {
    let id_claims = tokens["id_token"].as_str().and_then(decode_jwt_payload);
    let access_claims = tokens["access_token"].as_str().and_then(decode_jwt_payload);
    if let (Some(owner), Some(user)) = (
        id_claims.as_ref().and_then(user_id_from_claims),
        access_claims.as_ref().and_then(user_id_from_claims),
    ) {
        ensure!(
            owner == user,
            ErrorReason::LoginRequired.error(
                "ChatGPT tokens belong to different users. Sign back in to the selected account."
            )
        );
    }
    // Codex can switch workspaces by replacing the access token and
    // account_id together while retaining the old ID token for the same user.
    let explicit = tokens["account_id"].as_str().filter(|id| !id.is_empty());
    let selected = explicit.or_else(|| id_claims.as_ref().and_then(account_id_from_claims));
    let access = access_claims.as_ref().and_then(account_id_from_claims);
    if let (Some(selected), Some(bearer)) = (selected, access) {
        ensure!(
            selected == bearer,
            ErrorReason::LoginRequired.error(
                "ChatGPT access token belongs to another workspace. Sign back in to the selected workspace.",
            )
        );
    }
    if explicit.is_none()
        && let Some(id) = selected.or(access)
    {
        tokens["account_id"] = json!(id);
    }
    Ok(())
}

fn user_id_from_claims(claims: &Value) -> Option<&str> {
    let auth = claims.get("https://api.openai.com/auth")?;
    ["chatgpt_user_id", "user_id"]
        .into_iter()
        .find_map(|field| auth.get(field)?.as_str().filter(|value| !value.is_empty()))
}

pub(crate) fn account_id_from_claims(claims: &Value) -> Option<&str> {
    claims
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .filter(|account| !account.is_empty())
}

pub(crate) fn plan_type_from_claims(claims: &Value) -> Option<&str> {
    claims
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_plan_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
}

pub(crate) fn email_from_claims(claims: &Value) -> Option<&str> {
    claims
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|email| !email.is_empty())
}
