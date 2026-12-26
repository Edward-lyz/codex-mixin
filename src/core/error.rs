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
/// certificate chain is not trusted.
///
/// This is a property of the certificate the peer presented, not proof of an
/// interception proxy. A TLS-terminating proxy (Charles, mitmproxy, Fiddler,
/// a corporate MITM appliance) re-signs upstream certificates with its own
/// root and produces exactly these errors, but so do an expired, self-signed
/// or enterprise-reissued upstream certificate with no proxy involved. The
/// proxy policy is therefore reported separately, and certificate validation
/// is never relaxed for either cause.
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
///
/// Matches the rendered chain, so it is only for error chains that are already
/// known to be transport failures. Prefer the typed `tls_trust_failure` when
/// the error value is still available: a plain HTTP error whose body happens
/// to contain these words is not a TLS failure.
pub fn is_tls_trust_failure(chain: &str) -> bool {
    let chain = chain.to_ascii_lowercase();
    TLS_TRUST_MARKERS
        .iter()
        .any(|marker| chain.contains(marker))
}

/// Typed form of `is_tls_trust_failure`: the certificate decision rustls
/// actually made, found in the error chain.
///
/// reqwest 0.12 / hyper 1.x nest the `rustls::Error` inside two `io::Error`
/// wrappers (the connect layer and rustls's own `InvalidData`), so walking
/// `Error::source` alone never reaches it; `io::Error::get_ref` has to be
/// followed as well. Matching the typed variant keeps an ordinary HTTP error
/// or a request rejection from being reported as a TLS handshake failure.
pub fn tls_trust_failure(error: &(dyn Error + 'static)) -> bool {
    certificate_error(error).is_some()
}

/// The rustls certificate rejection in an error chain, if there is one.
fn certificate_error(error: &(dyn Error + 'static)) -> Option<rustls::CertificateError> {
    if let Some(rustls::Error::InvalidCertificate(reason)) = error.downcast_ref::<rustls::Error>() {
        return Some(reason.clone());
    }
    if let Some(io) = error.downcast_ref::<std::io::Error>()
        && let Some(inner) = io.get_ref()
        && let Some(reason) = certificate_error(inner)
    {
        return Some(reason);
    }
    error.source().and_then(certificate_error)
}

/// The fixed summary used in diagnostics. Deliberately free of any upstream
/// URL, header or free-form error text so a report can be shared verbatim.
pub const TLS_CERTIFICATE_EVENT: &str = "an upstream TLS certificate was not trusted";

/// Checks worth making when an upstream certificate is not trusted.
///
/// Neutral on purpose: it does not claim a proxy intercepted the request, and
/// it never suggests disabling certificate verification or trusting an
/// unknown root globally. The proxy is listed as one possibility to confirm,
/// alongside the upstream certificate itself.
pub const TLS_TRUST_HINT: &str = "upstream TLS certificate is not trusted. If a proxy is configured (Charles SSL Proxying, mitmproxy, Fiddler, corporate MITM), check whether it re-signs this host's certificates; bypass it with NO_PROXY or the system proxy exception list, or turn SSL Proxying off for that host. Otherwise check the upstream certificate itself: validity dates, the chain it presents, and whether an enterprise or self-signed CA must be trusted. `codex-mixin doctor` reports the proxy policy separately.";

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
