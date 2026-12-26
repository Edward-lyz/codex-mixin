use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use codex_mixin::error::is_tls_trust_failure;

use crate::cli::commands::doctor::{DoctorCheck, DoctorStatus};
use crate::cli::runtime::{daemon_metadata_path, default_log_file_path, load_daemon_metadata};

pub(super) fn check_gateway_log() -> DoctorCheck {
    // Follow the same choice as `service logs`, including `start --log-file`.
    let path = match gateway_log_path() {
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
                "cannot locate the gateway log because daemon metadata could not be read",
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
        .map_or(tail.as_ref(), |index| &tail[index..]);
    let errors = current_run
        .lines()
        .filter(|line| line.contains(" ERROR "))
        .count();
    Ok((bytes, errors))
}

/// The log the gateway actually writes, including `start --log-file`.
/// `Ok(None)` means the recorded path cannot be used safely.
fn gateway_log_path() -> anyhow::Result<Option<PathBuf>> {
    match load_daemon_metadata()? {
        Some(daemon) if daemon.log_file.is_relative() => Ok(None),
        Some(daemon) => Ok(Some(daemon.log_file)),
        None => Ok(Some(default_log_file_path())),
    }
}

/// The last line of the current gateway run that reports an upstream
/// certificate which is not trusted, if the run recorded one.
pub(super) fn latest_tls_trust_failure() -> Option<String> {
    let path = gateway_log_path().ok().flatten()?;
    let tail = current_run_tail(&path)?;
    tail.lines()
        .rfind(|line| is_tls_trust_failure(line))
        .map(|line| truncated(line, 240))
}

/// The tail of the log, cut to the most recent startup marker so only the
/// current run is inspected.
fn current_run_tail(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    let offset = metadata.len().saturating_sub(LOG_SCAN_TAIL_BYTES);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail);
    let start = tail.rfind(GATEWAY_START_MARKER).unwrap_or(0);
    Some(tail[start..].to_owned())
}

fn truncated(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        return raw.trim().to_owned();
    }
    let mut text: String = raw.trim().chars().take(max_chars).collect();
    text.push_str("...");
    text
}
