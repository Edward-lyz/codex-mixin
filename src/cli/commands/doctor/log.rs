use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use codex_mixin::error::TLS_CERTIFICATE_EVENT_MESSAGE;

use crate::cli::commands::doctor::{DoctorCheck, DoctorStatus};
use crate::cli::runtime::{daemon_metadata_path, load_daemon_metadata};

pub(super) fn check_gateway_log() -> DoctorCheck {
    // Follow the same choice as `service logs`, including `start --log-file`.
    let path = match resolved_gateway_log_path() {
        Ok(Some(path)) => path,
        Ok(None) => {
            // Legacy records have no startup directory. A same-named file in
            // the current directory could belong to an unrelated application.
            let recorded = load_daemon_metadata()
                .ok()
                .flatten()
                .map(|daemon| daemon.log_file)
                .unwrap_or_default();
            return DoctorCheck::new(
                "gateway_log",
                "Runtime log",
                DoctorStatus::Warning,
                "the recorded log path is relative and its startup directory is unknown",
            )
            .detail(recorded.display().to_string())
            .hint("run codex-mixin service logs from the gateway's startup directory");
        }
        Err(_) => {
            return DoctorCheck::new(
                "gateway_log",
                "Runtime log",
                DoctorStatus::Error,
                "cannot locate the gateway log because its metadata could not be read",
            )
            .detail(daemon_metadata_path().display().to_string());
        }
    };
    match scan_recent_log_errors(&path) {
        Ok((0, _)) => DoctorCheck::new(
            "gateway_log",
            "Runtime log",
            DoctorStatus::Warning,
            "log file is empty",
        )
        .detail(path.display().to_string()),
        Ok((bytes, 0)) => DoctorCheck::new(
            "gateway_log",
            "Runtime log",
            DoctorStatus::Ok,
            format!("log available, {bytes} bytes"),
        )
        .detail(path.display().to_string()),
        // A shared doctor report should not include arbitrary upstream error text.
        Ok((bytes, errors)) => DoctorCheck::new(
            "gateway_log",
            "Runtime log",
            DoctorStatus::Warning,
            format!(
                "log available, {bytes} bytes, {errors} error line(s) in the recent gateway log"
            ),
        )
        .detail(path.display().to_string())
        .hint("run codex-mixin service logs -n 200 for full context"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => DoctorCheck::new(
            "gateway_log",
            "Runtime log",
            DoctorStatus::Warning,
            "log file has not been created yet",
        )
        .detail(path.display().to_string()),
        Err(error) => DoctorCheck::new(
            "gateway_log",
            "Runtime log",
            DoctorStatus::Error,
            "log file could not be read",
        )
        .detail(format!("{}: {error}", path.display())),
    }
}

const LOG_SCAN_TAIL_BYTES: u64 = 64 * 1024;
const GATEWAY_START_MARKER: &str = "gateway process starting";

/// Return the file size and ERROR count since the last start in its tail.
fn scan_recent_log_errors(path: &Path) -> io::Result<(u64, usize)> {
    let tail = read_current_run(path)?;
    let errors = tail
        .current_run
        .lines()
        .filter(|line| line.contains(" ERROR "))
        .count();
    Ok((tail.bytes, errors))
}

/// A regular file's last 64 KiB, cut to the most recent startup marker so
/// only the latest run is inspected. The run may belong to a gateway process
/// that has already exited.
struct LogTail {
    bytes: u64,
    current_run: String,
}

fn read_current_run(path: &Path) -> io::Result<LogTail> {
    // Opening a named pipe for reading can block until a writer appears.
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular log file",
        ));
    }
    let mut file = fs::File::open(path)?;
    let bytes = file.metadata()?.len();
    let offset = bytes.saturating_sub(LOG_SCAN_TAIL_BYTES);
    file.seek(SeekFrom::Start(offset))?;
    let mut tail = Vec::new();
    file.take(bytes - offset).read_to_end(&mut tail)?;
    let tail = String::from_utf8_lossy(&tail);
    let current_run = tail
        .rfind(GATEWAY_START_MARKER)
        .map_or(tail.as_ref(), |index| &tail[index..])
        .to_owned();
    Ok(LogTail { bytes, current_run })
}

/// The log the gateway actually writes, including `start --log-file`.
/// `None` means the recorded path cannot be used safely.
fn gateway_log_path() -> Option<PathBuf> {
    resolved_gateway_log_path().ok().flatten()
}

fn resolved_gateway_log_path() -> anyhow::Result<Option<PathBuf>> {
    crate::cli::runtime::resolve_gateway_log_path(load_daemon_metadata)
}

/// What the latest recorded gateway run shows about upstream certificates.
pub(super) enum CertificateEvidence {
    /// The fixed event the gateway writes when it observes a typed
    /// certificate rejection. Free-form error text is not evidence.
    Rejected,
    /// The log was inspected and the latest run has no such event.
    Clear,
    /// No log could be inspected: no verifiable path, unreadable file, or no
    /// run recorded yet. This is unknown, not a clean bill of health.
    Unknown,
}

/// Reads the standalone certificate event message, never free-form error
/// text: a plain HTTP error or a rejected request that mentions certificates
/// must not be diagnosed as a TLS handshake failure. The gateway writes this
/// exact fixed message only when it observes the typed certificate rejection,
/// so a `gateway upstream request failed` line whose upstream response body
/// quotes the same words does not match it.
pub(super) fn latest_upstream_certificate_failure() -> CertificateEvidence {
    let Some(path) = gateway_log_path() else {
        return CertificateEvidence::Unknown;
    };
    match read_current_run(&path) {
        Ok(tail) if tail.current_run.trim().is_empty() => CertificateEvidence::Unknown,
        Ok(tail) => {
            let rejected = tail
                .current_run
                .lines()
                .any(|line| line.contains(TLS_CERTIFICATE_EVENT_MESSAGE));
            if rejected {
                CertificateEvidence::Rejected
            } else {
                CertificateEvidence::Clear
            }
        }
        Err(_) => CertificateEvidence::Unknown,
    }
}
