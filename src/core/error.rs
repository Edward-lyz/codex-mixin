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

/// Whether an error chain carries the certificate decision rustls actually
/// made.
///
/// This is a property of the certificate the peer presented, not proof of an
/// interception proxy. A TLS-terminating proxy (Charles, mitmproxy, Fiddler,
/// a corporate MITM appliance) re-signs upstream certificates with its own
/// root and produces exactly this rejection, but so do an expired, self-signed
/// or enterprise-reissued upstream certificate with no proxy involved. The
/// proxy policy is therefore reported separately, and certificate validation
/// is never relaxed for either cause.
///
/// Deliberately typed rather than a substring match on rendered error text:
/// an ordinary HTTP status, a request rejection or a configuration problem
/// whose message mentions certificates is not a handshake failure.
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

/// The human-readable log line the gateway writes for that event.
///
/// This line is for people reading `service logs`. Diagnostics do not consume
/// it: see [`TLS_CERTIFICATE_EVENT_NAME`] for the structured record.
pub const TLS_CERTIFICATE_EVENT_MESSAGE: &str =
    "upstream_tls_certificate_untrusted: an upstream TLS certificate was not trusted";

/// The `event` field of the structured certificate record.
pub const TLS_CERTIFICATE_EVENT_NAME: &str = "upstream_tls_certificate_untrusted";

/// The `message` field of that record, carrying no upstream text at all.
pub const TLS_CERTIFICATE_EVENT_SUMMARY: &str = "an upstream TLS certificate was not trusted";

/// Which module emitted the structured certificate record. Diagnostics match
/// it too, so a record that merely quotes the summary is not evidence.
pub const TLS_CERTIFICATE_EVENT_MODULE: &str = "codex_mixin::runtime::server::error_response";

/// Environment variable naming the structured diagnostics event file.
///
/// The gateway is started by the CLI, which resolves the state directory and
/// passes the path down; the server layer itself must not consult stored
/// configuration, so it reads only this variable. Records are one JSON
/// object per line, which keeps an event distinguishable from free-form log
/// text that happens to quote the same words.
pub const DIAGNOSTIC_EVENTS_FILE_ENV: &str = "CODEX_MIXIN_DIAGNOSTIC_EVENTS_FILE";

/// The run marker written once a gateway holds its running identity, so a
/// later reader can tell an old run's certificate failure from this run's.
pub const GATEWAY_RUN_STARTED_EVENT: &str = "gateway_run_started";

/// A structured diagnostics record: fixed fields only, never upstream text.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct DiagnosticEvent<'a> {
    pub event: &'a str,
    pub module: &'a str,
    pub message: &'a str,
}

/// The certificate rejection event, as a structured record.
pub fn tls_certificate_event() -> DiagnosticEvent<'static> {
    DiagnosticEvent {
        event: TLS_CERTIFICATE_EVENT_NAME,
        module: TLS_CERTIFICATE_EVENT_MODULE,
        message: TLS_CERTIFICATE_EVENT_SUMMARY,
    }
}

/// The event file the gateway was told to write, if the CLI configured one.
pub fn diagnostic_events_path_from_env() -> Option<std::path::PathBuf> {
    std::env::var_os(DIAGNOSTIC_EVENTS_FILE_ENV)
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Appends one structured event. Best-effort by contract: diagnostics must
/// never change the outcome of a request or of a start, so a write failure is
/// reported on the log and otherwise ignored.
pub fn record_diagnostic_event(event: &DiagnosticEvent<'_>) {
    let Some(path) = diagnostic_events_path_from_env() else {
        return;
    };
    if let Err(error) = append_diagnostic_event(&path, event) {
        tracing::warn!(
            error = %format!("{error:#}"),
            "a diagnostics event could not be recorded"
        );
    }
}

fn append_diagnostic_event(
    path: &std::path::Path,
    event: &DiagnosticEvent<'_>,
) -> anyhow::Result<()> {
    use std::io::Write as _;

    use anyhow::Context as _;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create diagnostics event directory {}", parent.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open diagnostics event file {}", path.display()))?;
    let mut line = serde_json::to_vec(event).context("serialize a diagnostics event")?;
    line.push(b'\n');
    file.write_all(&line)
        .with_context(|| format!("append to diagnostics event file {}", path.display()))?;
    Ok(())
}

/// Whether the latest gateway run recorded a certificate rejection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CertificateEvidence {
    /// A structured certificate event was recorded for the latest run.
    Rejected,
    /// The event file was read and the latest run has no such event.
    Clear,
    /// No event file could be read, or no run was recorded. Not a clean bill
    /// of health: an absent file proves nothing about the upstream.
    Unknown,
}

/// Reads structured events for the latest gateway run only.
///
/// The path is supplied by the caller because resolving the state directory
/// belongs to the CLI. Only whole JSON lines whose `event` *and* `module`
/// fields match count as evidence, so arbitrary upstream error text, a quoted
/// summary, or a malformed line can never be diagnosed as a TLS failure.
pub fn latest_certificate_evidence(path: &std::path::Path) -> CertificateEvidence {
    use std::io::{Read as _, Seek as _, SeekFrom};

    const TAIL_BYTES: u64 = 64 * 1024;

    let Ok(metadata) = std::fs::metadata(path) else {
        return CertificateEvidence::Unknown;
    };
    if !metadata.is_file() {
        return CertificateEvidence::Unknown;
    }
    let read = (|| -> std::io::Result<String> {
        let mut file = std::fs::File::open(path)?;
        let bytes = file.metadata()?.len();
        let offset = bytes.saturating_sub(TAIL_BYTES);
        file.seek(SeekFrom::Start(offset))?;
        let mut tail = Vec::new();
        file.take(bytes - offset).read_to_end(&mut tail)?;
        Ok(String::from_utf8_lossy(&tail).into_owned())
    })();
    let Ok(tail) = read else {
        return CertificateEvidence::Unknown;
    };
    let mut saw_run = false;
    let mut rejected = false;
    for line in tail.lines() {
        let Ok(event) = serde_json::from_str::<DiagnosticEvent<'_>>(line) else {
            continue;
        };
        if event.event == GATEWAY_RUN_STARTED_EVENT {
            saw_run = true;
            rejected = false;
            continue;
        }
        if event.event == TLS_CERTIFICATE_EVENT_NAME && event.module == TLS_CERTIFICATE_EVENT_MODULE
        {
            saw_run = true;
            rejected = true;
        }
    }
    if !saw_run {
        return CertificateEvidence::Unknown;
    }
    if rejected {
        CertificateEvidence::Rejected
    } else {
        CertificateEvidence::Clear
    }
}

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
