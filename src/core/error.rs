use axum::http::StatusCode;
use std::error::Error;

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("unauthorized")]
    Unauthorized,
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("request body is too large")]
    PayloadTooLarge,
    #[error("upstream error: {0}")]
    Upstream(String),
    #[error("{context} returned {status}: {body}")]
    UpstreamStatus {
        status: StatusCode,
        body: String,
        content_type: Option<axum::http::HeaderValue>,
        context: String,
    },
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Lower-case markers of a TLS handshake that failed because the peer
/// certificate chain is not trusted. A TLS-terminating interception proxy
/// (Charles, mitmproxy, Fiddler, corporate MITM appliances) re-signs upstream
/// certificates with its own root, which no client here trusts; model
/// discovery, speed tests and streaming output then all fail at once.
const TLS_TRUST_MARKERS: &[&str] = &[
    "unknownissuer",
    "unknown ca",
    "invalid peer certificate",
    "certificate verify failed",
    "unable to get local issuer certificate",
    "self-signed certificate",
    "self signed certificate",
];

/// Whether an error chain reports an upstream certificate that is not trusted.
pub fn is_tls_trust_failure(chain: &str) -> bool {
    let chain = chain.to_ascii_lowercase();
    TLS_TRUST_MARKERS
        .iter()
        .any(|marker| chain.contains(marker))
}

/// What a user can do about an upstream certificate that is not trusted.
pub const TLS_TRUST_HINT: &str = "upstream TLS certificate is not trusted: a TLS-terminating proxy (Charles, mitmproxy, Fiddler, corporate MITM) re-signs upstream certificates with a root codex-mixin does not trust. Bypass the proxy for the upstream host (NO_PROXY, the system proxy exception list, or Charles SSL Proxying off for that host) and retry; `codex-mixin doctor` confirms it.";

pub fn format_error_chain(error: &(dyn Error + 'static)) -> String {
    let mut chain = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        chain.push_str(": ");
        chain.push_str(&error.to_string());
        source = error.source();
    }
    chain
}
