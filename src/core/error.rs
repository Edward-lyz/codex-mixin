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
    // A relay may echo credentials or the entire prompt in an error. Only the
    // HTTP passthrough adapter should copy that body, never Display or a log.
    #[error("{context} returned {status}")]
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

// Internal tags travel through Other so adding presentation metadata does
// not add variants to the public, exhaustively matched GatewayError.
#[derive(Debug, thiserror::Error)]
#[error("bad request: {0}")]
pub(crate) struct ModelUnavailable(pub String);

/// A provider or a localized stream event already supplied the final text.
#[derive(Debug, thiserror::Error)]
#[error("upstream error: {0}")]
pub(crate) struct UpstreamReported(pub String);

/// Why an operation failed, in terms a user can act on.
///
/// The serialized name is the `error.reason` value of the CLI JSON contract
/// and the key of the localized text in `shared/locales/errors.json`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorReason {
    ConnectionFailed,
    Timeout,
    CertificateUntrusted,
    LoginRequired,
    CredentialsRejected,
    AccessDenied,
    QuotaExhausted,
    RateLimited,
    ProviderUnavailable,
    EndpointNotFound,
    RequestRejected,
    RequestInvalid,
    RequestTooLarge,
    RequestBlocked,
    GatewayKeyRejected,
    ModelUnavailable,
    SessionExpired,
    SetupRequired,
    ProviderNotFound,
    GatewayNotRunning,
    GatewayStartFailed,
    GatewayStopFailed,
    PortInUse,
    ChangedElsewhere,
    PermissionDenied,
    DiskFull,
    InvalidConfiguration,
    InvalidArguments,
    Internal,
    /// Display only. Unclassified JSON errors still carry a null reason.
    Unknown,
}

/// A failure whose reason is known where it is raised. `Display` is the plain
/// message, so adding a reason never changes logs or `error.message`; an
/// `anyhow` context would.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ReasonedError {
    pub(crate) reason: ErrorReason,
    pub(crate) message: String,
    /// Only allowlisted metadata may be shared by the control surfaces.
    pub diagnostic: Option<String>,
}

impl ErrorReason {
    /// Builds an error with this reason.
    pub fn error(self, message: impl Into<String>) -> anyhow::Error {
        ReasonedError {
            reason: self,
            message: message.into(),
            diagnostic: None,
        }
        .into()
    }

    /// The reason behind a failed response from a provider.
    pub fn from_status(status: StatusCode) -> Self {
        match status {
            StatusCode::UNAUTHORIZED => Self::CredentialsRejected,
            StatusCode::PAYMENT_REQUIRED => Self::QuotaExhausted,
            StatusCode::FORBIDDEN => Self::AccessDenied,
            StatusCode::NOT_FOUND => Self::EndpointNotFound,
            StatusCode::PAYLOAD_TOO_LARGE => Self::RequestTooLarge,
            StatusCode::TOO_MANY_REQUESTS => Self::RateLimited,
            StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => Self::Timeout,
            _ if status.is_client_error() => Self::RequestRejected,
            _ => Self::ProviderUnavailable,
        }
    }

    /// Finds the reason in an error chain. Only error types, I/O kinds and
    /// HTTP statuses count; message text is never inspected, because it can
    /// quote a provider or a prompt.
    pub fn of(error: &(dyn Error + 'static)) -> Option<Self> {
        if tls_trust_failure(error) {
            return Some(Self::CertificateUntrusted);
        }
        let mut current = Some(error);
        while let Some(error) = current {
            if let Some(reason) = Self::of_type(error) {
                return Some(reason);
            }
            current = error.source();
        }
        None
    }

    fn of_type(error: &(dyn Error + 'static)) -> Option<Self> {
        if let Some(error) = error.downcast_ref::<ReasonedError>() {
            Some(error.reason)
        } else if let Some(error) = error.downcast_ref::<GatewayError>() {
            Self::of_gateway(error)
        } else if let Some(error) = error.downcast_ref::<reqwest::Error>() {
            Self::of_http(error)
        } else if error.is::<tokio::time::error::Elapsed>() {
            Some(Self::Timeout)
        } else {
            error.downcast_ref::<std::io::Error>().and_then(Self::of_io)
        }
    }

    fn of_gateway(error: &GatewayError) -> Option<Self> {
        match error {
            GatewayError::BadRequest(_) | GatewayError::Json(_) => Some(Self::RequestInvalid),
            GatewayError::Unauthorized => Some(Self::GatewayKeyRejected),
            GatewayError::Forbidden(_) => Some(Self::RequestBlocked),
            GatewayError::PayloadTooLarge => Some(Self::RequestTooLarge),
            GatewayError::Upstream(_) => Some(Self::ProviderUnavailable),
            GatewayError::UpstreamStatus { status, .. } => Some(Self::from_status(*status)),
            // Transparent variants skip the wrapped error in `source`.
            GatewayError::Http(error) => Self::of(error),
            GatewayError::Io(error) => Self::of(error).or(Some(Self::Internal)),
            GatewayError::Other(error) if error.is::<ModelUnavailable>() => {
                Some(Self::ModelUnavailable)
            }
            GatewayError::Other(error) if error.is::<UpstreamReported>() => None,
            GatewayError::Other(error) => Self::of(error.as_ref()).or(Some(Self::Internal)),
        }
    }

    fn of_http(error: &reqwest::Error) -> Option<Self> {
        if error.is_timeout() {
            Some(Self::Timeout)
        } else if let Some(status) = error.status() {
            Some(Self::from_status(status))
        } else if error.is_builder() {
            None
        } else if error.is_decode() {
            Some(Self::ProviderUnavailable)
        } else {
            Some(Self::ConnectionFailed)
        }
    }

    fn of_io(error: &std::io::Error) -> Option<Self> {
        match error.kind() {
            std::io::ErrorKind::AddrInUse => Some(Self::PortInUse),
            std::io::ErrorKind::PermissionDenied => Some(Self::PermissionDenied),
            std::io::ErrorKind::StorageFull => Some(Self::DiskFull),
            std::io::ErrorKind::TimedOut => Some(Self::Timeout),
            _ => None,
        }
    }

    /// What happened, in the current language.
    pub fn title(self) -> String {
        self.text("title")
    }

    /// What to do about it, in the current language.
    pub fn hint(self) -> String {
        self.text("hint")
    }

    fn text(self, part: &str) -> String {
        let name = serde_json::to_value(self).unwrap_or_default();
        let name = name.as_str().unwrap_or("unknown");
        rust_i18n::t!(format!("error.reason.{name}.{part}")).into_owned()
    }

    /// One readable line that keeps the original message as its detail.
    pub fn describe(self, detail: &str) -> String {
        rust_i18n::t!(
            "error.inline",
            title = self.title(),
            hint = self.hint(),
            detail = detail
        )
        .into_owned()
    }
}

/// The label shown before an original error message.
pub fn details_label() -> String {
    rust_i18n::t!("error.details").into_owned()
}

/// The text a coding client shows for a gateway failure. The error's own
/// message must already be safe to send to the client.
pub fn client_message(error: &(dyn Error + 'static)) -> String {
    // Display adds a log prefix. A relayed stream event already has its final text.
    if let Some(GatewayError::Other(inner)) = error.downcast_ref::<GatewayError>()
        && let Some(UpstreamReported(message)) = inner.downcast_ref()
    {
        return message.clone();
    }
    let message = error.to_string();
    match ErrorReason::of(error) {
        Some(reason) => reason.describe(&message),
        None => message,
    }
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

/// Where the process writes structured diagnostics events, one JSON object
/// per line. Fixed fields only, so an event is never confused with free-form
/// log text that happens to quote the same words.
///
/// The CLI resolves the state directory and installs the path once, before
/// the gateway starts; the server layer must not consult stored
/// configuration, so it only ever reads this cell. A process-wide cell rather
/// than an environment variable because the foreground gateway *is* this
/// process: an inherited variable would configure the daemon child but leave
/// the common foreground entrypoint unconfigured.
static DIAGNOSTIC_EVENTS_PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Installs the event file location for this process.
///
/// Idempotent and safe to call for every CLI command: only a gateway writes
/// events, so installing the path for a report command has no effect beyond
/// remembering where its events would go.
pub fn configure_diagnostic_events(path: std::path::PathBuf) {
    let _ = DIAGNOSTIC_EVENTS_PATH.set(path);
}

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

/// The event file the CLI configured, if it configured one.
pub fn diagnostic_events_path() -> Option<&'static std::path::Path> {
    DIAGNOSTIC_EVENTS_PATH
        .get()
        .map(std::path::PathBuf::as_path)
}

/// Enqueues one structured event. Best-effort by contract: diagnostics never
/// change the outcome of a request or of a start.
///
/// One bounded queue and one writer thread, rather than a thread per event.
/// That is what keeps the two properties this record needs:
///
/// * **Ordering.** The run marker and a later certificate event are written
///   in the order they were recorded. Separate threads could append them in
///   either order, and the reader clears an earlier rejection when it sees a
///   run marker, so a marker landing after its own run's event would make
///   doctor miss a real failure.
/// * **Bounded blocking.** A target that blocks on open, such as a FIFO,
///   parks at most the single writer thread instead of accumulating one
///   blocked thread per failed request.
///
/// A full queue or a failed write drops the record and logs that diagnostics
/// are unavailable; neither is allowed to affect startup or an HTTP outcome.
/// The channel is bounded so a wedged writer cannot grow memory either, and
/// `try_send` means the request path never waits for it.
pub fn record_diagnostic_event(event: &DiagnosticEvent<'_>) {
    let Some(path) = diagnostic_events_path().map(std::path::Path::to_path_buf) else {
        return;
    };
    let Ok(mut line) = serde_json::to_vec(event) else {
        return;
    };
    line.push(b'\n');
    let Some(writer) = diagnostic_event_writer(path) else {
        return;
    };
    if writer.try_send(line).is_err() {
        tracing::warn!("diagnostics events are unavailable; dropping an event");
    }
}

/// How many events may wait for the writer before new ones are dropped.
///
/// A certificate failure is reported once per process, so a healthy gateway
/// uses two slots at most. The bound only matters when the target is wedged.
const DIAGNOSTIC_EVENT_QUEUE_CAPACITY: usize = 64;

enum DiagnosticEventWriter {
    Ready(std::sync::mpsc::SyncSender<Vec<u8>>),
    Unavailable,
}

static DIAGNOSTIC_EVENT_WRITER: std::sync::OnceLock<DiagnosticEventWriter> =
    std::sync::OnceLock::new();

fn diagnostic_event_writer(
    path: std::path::PathBuf,
) -> Option<&'static std::sync::mpsc::SyncSender<Vec<u8>>> {
    match DIAGNOSTIC_EVENT_WRITER.get_or_init(|| {
        let (sender, receiver) =
            std::sync::mpsc::sync_channel::<Vec<u8>>(DIAGNOSTIC_EVENT_QUEUE_CAPACITY);
        match std::thread::Builder::new()
            .name("diagnostic-event-writer".to_owned())
            .spawn(move || run_diagnostic_event_writer(path, receiver))
        {
            Ok(_) => DiagnosticEventWriter::Ready(sender),
            Err(error) => {
                tracing::warn!(%error, "the diagnostics event writer could not start");
                DiagnosticEventWriter::Unavailable
            }
        }
    }) {
        DiagnosticEventWriter::Ready(sender) => Some(sender),
        DiagnosticEventWriter::Unavailable => None,
    }
}

fn run_diagnostic_event_writer(
    path: std::path::PathBuf,
    receiver: std::sync::mpsc::Receiver<Vec<u8>>,
) {
    while let Ok(line) = receiver.recv() {
        if let Err(error) = append_diagnostic_event(&path, &line) {
            tracing::warn!(
                error = %format!("{error:#}"),
                "a diagnostics event could not be recorded"
            );
        }
    }
}

fn append_diagnostic_event(path: &std::path::Path, line: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;

    use anyhow::Context as _;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create diagnostics event directory {}", parent.display()))?;
    }
    // Refuse a non-regular target *before* opening it, exactly as the bounded
    // reader does: a FIFO blocks on open until a reader appears, and a device
    // is not a diagnostics record. The path is CLI-resolved state, so an
    // unexpected file type is refused rather than written to.
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && !metadata.file_type().is_file()
    {
        anyhow::bail!("diagnostics event target is not a regular file");
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open diagnostics event file {}", path.display()))?;
    // The target could have been replaced between the check and the open.
    if !file.metadata()?.is_file() {
        anyhow::bail!("diagnostics event target is not a regular file");
    }
    file.write_all(line)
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

    // Opening a FIFO for reading blocks until a writer appears, so only a
    // regular file is inspected, exactly as for the gateway log reader.
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return CertificateEvidence::Unknown;
    };
    if !metadata.file_type().is_file() {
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
