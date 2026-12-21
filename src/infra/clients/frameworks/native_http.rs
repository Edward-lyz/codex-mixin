use anyhow::{Context, anyhow};
use serde_json::Value;

/// Raised when the native app's loopback API refuses connections, normally
/// because the desktop app is not running. Transport details stay out of
/// user-facing integration errors.
#[derive(Debug)]
pub(super) struct Unavailable;

impl std::fmt::Display for Unavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("native application is unavailable; open it and retry")
    }
}

impl std::error::Error for Unavailable {}

pub(super) fn unavailable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Unavailable>().is_some()
}

fn transport_error(error: reqwest::Error) -> anyhow::Error {
    if error.is_connect() {
        return anyhow::Error::new(Unavailable);
    }
    if error.is_timeout() {
        return anyhow!("native application did not respond in time; retry");
    }
    tracing::debug!(?error, "native application API request failed");
    anyhow!("native application API request failed")
}

/// Native desktop APIs only: no proxy, redirects, external hosts or raw error
/// bodies. The dedicated runtime also permits synchronous status inspection
/// from a blocking worker without nesting the caller's Tokio runtime.
pub(super) fn request(
    method: reqwest::Method,
    url: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> anyhow::Result<Value> {
    let url = reqwest::Url::parse(url)?;
    anyhow::ensure!(
        url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "native application API must use an explicit loopback HTTP address"
    );
    let token = token.map(str::to_owned);
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async move {
                let timeout = if method == reqwest::Method::GET {
                    2
                } else {
                    15
                };
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(std::time::Duration::from_secs(2))
                    .timeout(std::time::Duration::from_secs(timeout))
                    .build()?;
                let mut request = client.request(method, url);
                if let Some(token) = token {
                    request = request.bearer_auth(token);
                }
                if let Some(body) = body {
                    anyhow::ensure!(
                        serde_json::to_vec(&body)?.len() <= 1_048_576,
                        "native app request is too large"
                    );
                    request = request.json(&body);
                }
                let mut response = request.send().await.map_err(transport_error)?;
                anyhow::ensure!(
                    response.status().is_success(),
                    "native app API returned HTTP {}",
                    response.status()
                );
                anyhow::ensure!(
                    response
                        .content_length()
                        .is_none_or(|length| length <= 1_048_576),
                    "native app response is too large"
                );
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
                    anyhow::ensure!(
                        bytes.len().saturating_add(chunk.len()) <= 1_048_576,
                        "native app response is too large"
                    );
                    bytes.extend_from_slice(&chunk);
                }
                if bytes.is_empty() {
                    return Ok(Value::Null);
                }
                serde_json::from_slice(&bytes).context("invalid native app API JSON")
            })
    })
    .join()
    .map_err(|_| anyhow::anyhow!("native app HTTP worker failed"))?
}

pub(super) fn identifier(value: &str) -> anyhow::Result<&str> {
    anyhow::ensure!(
        !value.is_empty()
            && value.len() <= 256
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
        "invalid native application identifier"
    );
    Ok(value)
}
