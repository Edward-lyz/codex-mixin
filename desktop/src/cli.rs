//! Runs the real `codex-mixin` CLI. The desktop shell never reads or writes
//! CLI state itself: every query and change goes through `--no-tui` commands
//! whose JSON output and structured errors form the contract.

use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use smol::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader};
use smol::{Timer, future, process};

const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const QUERY_TIMEOUT: Duration = Duration::from_secs(90);
const CHANGE_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// Daemons such as `service start` inherit the pipes; once the CLI exits its
/// own output is complete after this drain window.
const PIPE_DRAIN: Duration = Duration::from_secs(3);
const PROGRESS_PREFIX: &str = "MIXIN_PROGRESS ";
/// Tokio otherwise starts one worker per logical CPU for every short query.
const QUERY_WORKER_THREADS: &str = "2";

#[cfg(windows)]
const CLI_NAME: &str = "codex-mixin.exe";
#[cfg(not(windows))]
const CLI_NAME: &str = "codex-mixin";

/// A failed CLI call. `committed` mirrors the CLI error envelope: `Some(true)`
/// means the configuration was saved before the failure, `None` means unknown.
#[derive(Clone, Debug)]
pub struct CliError {
    /// Readable text followed by the technical detail, for page errors.
    pub message: String,
    /// The readable text alone and the CLI's shareable diagnostic, when the CLI
    /// reported an error envelope.
    pub report: Option<ErrorReport>,
    pub committed: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct ErrorReport {
    pub summary: String,
    pub detail: String,
}

impl CliError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            report: None,
            committed: None,
        }
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

pub type CliResult<T> = Result<T, CliError>;

/// Receives `MIXIN_PROGRESS` lines while a change runs.
pub type Progress = Arc<dyn Fn(String) + Send + Sync>;

/// A secret passed through the child environment and referenced on the
/// command line as `@env:NAME`, so it never enters argv or logs.
#[derive(Clone)]
pub struct Secret {
    pub variable: &'static str,
    pub value: String,
}

pub struct Cli {
    executable: PathBuf,
    /// Changes run one at a time; read-only queries never wait behind them.
    change_gate: Mutex<()>,
    panel: Mutex<Option<BrowserPanel>>,
    panel_closing: AtomicBool,
}

struct BrowserPanel {
    child: process::Child,
    url: String,
}

impl Cli {
    /// Trusts only the packaged binary beside the app or a repository build,
    /// never `PATH` or the current directory.
    pub fn locate() -> anyhow::Result<Arc<Self>> {
        let current = std::env::current_exe()?;
        let directory = current
            .parent()
            .ok_or_else(|| anyhow::anyhow!("the desktop executable has no parent directory"))?;
        let packaged = directory.join(CLI_NAME);
        if packaged.is_file() {
            return Ok(Arc::new(Self::new(packaged)));
        }
        for ancestor in directory.ancestors() {
            if !ancestor.join("Cargo.toml").is_file() || !ancestor.join("src/main.rs").is_file() {
                continue;
            }
            // Development builds use whichever profile was built last.
            let newest = ["release", "debug"]
                .iter()
                .map(|profile| ancestor.join("target").join(profile).join(CLI_NAME))
                .filter_map(|candidate| {
                    let modified = candidate.metadata().and_then(|meta| meta.modified()).ok()?;
                    Some((modified, candidate))
                })
                .max_by_key(|(modified, _)| *modified);
            if let Some((_, candidate)) = newest {
                return Ok(Arc::new(Self::new(candidate)));
            }
        }
        anyhow::bail!("{}", rust_i18n::t!("cli.missing"))
    }

    fn new(executable: PathBuf) -> Self {
        Self {
            executable,
            change_gate: Mutex::new(()),
            panel: Mutex::new(None),
            panel_closing: AtomicBool::new(false),
        }
    }

    /// Starts a loopback panel and keeps its child alive for the desktop session.
    pub fn plugin_page_url(&self, id: &str) -> CliResult<String> {
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return Err(CliError::new("invalid plugin id"));
        }
        let mut panel = self
            .panel
            .lock()
            .map_err(|_| CliError::new("panel lock unavailable"))?;
        if self.panel_closing.load(Ordering::Acquire) {
            return Err(CliError::new("panel is shutting down"));
        }
        if let Some(existing) = panel.as_mut()
            && matches!(existing.child.try_status(), Ok(None))
        {
            return Ok(format!("{}&plugin-page={id}", existing.url));
        }
        let mut command = Command::new(&self.executable);
        command.args(["--json-errors", "panel", "--bind", "127.0.0.1:0", "--json"]);
        hide_console_window(&mut command);
        let mut child = process::Command::from(command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| CliError::new(error.to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CliError::new("missing panel startup output"))?;
        let url = smol::block_on(future::race(
            async move {
                let mut line = String::new();
                BufReader::new(stdout)
                    .read_line(&mut line)
                    .await
                    .map_err(|error| CliError::new(error.to_string()))?;
                let record: Value = serde_json::from_str(&line)
                    .map_err(|_| CliError::new("invalid panel startup record"))?;
                if let Some(urls) = record["urls"].as_array() {
                    for url in urls.iter().filter_map(Value::as_str) {
                        if let Some(url) = url.strip_prefix("http://127.0.0.1:")
                            && let Some((port, token)) = url.split_once("/#home&token=")
                            && port.parse::<u16>().is_ok_and(|port| port != 0)
                            && token.len() == 64
                            && token.bytes().all(|b| b.is_ascii_hexdigit())
                        {
                            return Ok(format!("http://127.0.0.1:{port}/#plugins&token={token}"));
                        }
                    }
                }
                Err(CliError::new("panel did not provide a loopback access URL"))
            },
            async {
                Timer::after(Duration::from_secs(10)).await;
                Err(CliError::new("timed out starting the plugin page panel"))
            },
        ))?;
        let target = format!("{url}&plugin-page={id}");
        *panel = Some(BrowserPanel { child, url });
        if self.panel_closing.load(Ordering::Acquire) {
            panel.take();
            return Err(CliError::new("panel is shutting down"));
        }
        Ok(target)
    }

    pub fn close_browser_panel(&self) {
        self.panel_closing.store(true, Ordering::Release);
        if let Ok(mut panel) = self.panel.try_lock() {
            panel.take();
        }
    }

    /// Runs a read-only command and decodes its JSON output.
    pub fn query<T: DeserializeOwned>(&self, args: &[&str]) -> CliResult<T> {
        // The first view of an existing Node plugin can provision a runtime.
        let timeout = if args.starts_with(&["plugin", "view"]) {
            CHANGE_TIMEOUT
        } else {
            QUERY_TIMEOUT
        };
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let output = self.execute(&args, &[], timeout, true, None)?;
        serde_json::from_str(&output).map_err(|error| {
            CliError::new(rust_i18n::t!(
                "cli.invalid_json",
                command = args.first().map_or("", String::as_str),
                error = error.to_string()
            ))
        })
    }

    /// Runs a configuration change. With `apply`, a successful change is
    /// followed by `config apply`; an apply failure reports the change as saved.
    pub fn change(
        &self,
        args: &[String],
        secrets: &[Secret],
        apply: bool,
        _repair_startup_on_denied: bool,
        progress: Option<Progress>,
    ) -> CliResult<String> {
        let _gate = self
            .change_gate
            .lock()
            .map_err(|_| CliError::new(rust_i18n::t!("cli.gate_poisoned")))?;
        let result = self.execute(args, secrets, CHANGE_TIMEOUT, false, progress.clone());
        #[cfg(windows)]
        let result = match result {
            Err(error)
                if _repair_startup_on_denied
                    && args == ["service", "autostart", "enable", "--json"]
                    && startup_task_access_denied(&error.message) =>
            {
                self.repair_startup_task(progress.clone())
            }
            other => other,
        };
        // A failure after the configuration was committed still applies it,
        // so the gateway serves what the CLI saved.
        let saved = match &result {
            Ok(_) => true,
            Err(error) => error.committed == Some(true),
        };
        if !apply || !saved {
            return result;
        }
        let apply_args = ["config".to_owned(), "apply".to_owned()];
        let applied = self.execute(&apply_args, &[], CHANGE_TIMEOUT, false, progress);
        match (result, applied) {
            (Ok(output), Ok(applied)) => Ok(format!("{output}\n{applied}").trim().to_owned()),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(CliError {
                message: rust_i18n::t!("cli.apply_failed", error = error.message).into(),
                report: error.report,
                committed: Some(true),
            }),
        }
    }

    #[cfg(windows)]
    fn repair_startup_task(&self, progress: Option<Progress>) -> CliResult<String> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        const REPAIR_SCRIPT: &str = include_str!("../windows/restore-gateway.ps1");
        let system_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let Some(powershell) = system_root
            .map(|root| root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
            .filter(|powershell| powershell.is_file())
        else {
            return Err(CliError::new(rust_i18n::t!(
                "cli.startup_repair_unavailable"
            )));
        };
        if let Some(progress) = &progress {
            progress(rust_i18n::t!("cli.startup_repair_authorization").into_owned());
        }
        // The repair code comes from the app build. Only the paired CLI's
        // path is passed separately, without interpolating it into scripts.
        let command_text = format!(
            "& {{\n{REPAIR_SCRIPT}\n}} -CliPath $env:CODEX_MIXIN_REPAIR_CLI -RestoreAutostart -RepairLegacyTask"
        );
        let encoded = STANDARD.encode(
            command_text
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let mut command = Command::new(powershell);
        command
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand"])
            .arg(encoded)
            .env("CODEX_MIXIN_REPAIR_CLI", &self.executable);
        capture(command, &[], CHANGE_TIMEOUT, false, progress).map_err(|error| {
            CliError::new(rust_i18n::t!(
                "cli.startup_repair_failed",
                error = error.message
            ))
        })
    }

    fn execute(
        &self,
        args: &[String],
        secrets: &[Secret],
        timeout: Duration,
        read_only: bool,
        progress: Option<Progress>,
    ) -> CliResult<String> {
        let mut command = self.command(args)?;
        if read_only && std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
            command.env("TOKIO_WORKER_THREADS", QUERY_WORKER_THREADS);
        }
        for secret in secrets {
            command.env(secret.variable, &secret.value);
        }
        capture(command, secrets, timeout, read_only, progress)
    }

    fn command(&self, args: &[String]) -> CliResult<Command> {
        let mut command = Command::new(&self.executable);
        command.arg("--no-tui").arg("--json-errors").args(args);
        #[cfg(target_os = "macos")]
        {
            // Finder launches with a system-only PATH. Package-manager scripts
            // can be found by absolute path but still need their interpreters.
            let inherited = std::env::var_os("PATH");
            let paths = inherited
                .iter()
                .flat_map(std::env::split_paths)
                .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
            let path =
                std::env::join_paths(paths).map_err(|error| CliError::new(error.to_string()))?;
            command.env("PATH", path);
        }
        if let Some(directory) = self.executable.parent() {
            command.current_dir(directory);
        }
        Ok(command)
    }
}

pub(crate) fn startup_task_access_denied(message: &str) -> bool {
    if message == rust_i18n::t!("panel.startup_access_denied").as_ref() {
        return true;
    }
    message.contains("0x80070005")
        && ["register", "start", "stop"].iter().any(|operation| {
            message.contains(&format!("{operation} gateway scheduled task failed"))
        })
}

/// Blocks the dedicated CLI worker. Never call on the GPUI foreground executor.
fn capture(
    mut command: Command,
    secrets: &[Secret],
    timeout: Duration,
    read_only: bool,
    progress: Option<Progress>,
) -> CliResult<String> {
    // GUI callers never hand a terminal to the CLI; DUCX relies on this
    // to open its own visible QR login window.
    hide_console_window(&mut command);
    let mut child = process::Command::from(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            CliError::new(rust_i18n::t!("cli.spawn_failed", error = error.to_string()))
        })?;
    let mut stdout = PipeBuffer::default();
    let mut stderr = PipeBuffer::default();
    // Keep the plain CLI worker's QoS, but wake on exit or pipe readiness
    // instead of polling the process and starting two more threads per query.
    let status = smol::block_on(async {
        let pipes = future::zip(
            stdout.read(child.stdout.take(), None, &[]),
            stderr.read(child.stderr.take(), progress, secrets),
        );
        let mut pipes = std::pin::pin!(pipes);
        let mut exit = std::pin::pin!(wait_with_deadline(&mut child, timeout, read_only));
        let status = future::or(async { Some(exit.as_mut().await) }, async {
            pipes.as_mut().await;
            None
        })
        .await;
        match status {
            None => exit.await,
            Some(Err(error)) => Err(error),
            Some(Ok(status)) => {
                // A daemon may still hold either write end after the CLI exits.
                future::or(
                    async {
                        pipes.await;
                    },
                    async {
                        Timer::after(PIPE_DRAIN).await;
                    },
                )
                .await;
                Ok(status)
            }
        }
    })?;
    let output = redact(stdout.collect()?, secrets);
    let errors = stderr.collect()?;
    if status.success() {
        return Ok(output);
    }
    Err(decode_error(
        &redact(errors, secrets),
        &output,
        status.code(),
    ))
}

async fn wait_with_deadline(
    child: &mut process::Child,
    timeout: Duration,
    read_only: bool,
) -> CliResult<ExitStatus> {
    let status = future::or(
        async {
            child
                .status()
                .await
                .map_err(|error| CliError::new(error.to_string()))
        },
        async {
            Timer::after(timeout).await;
            let key = if read_only {
                "cli.query_timeout"
            } else {
                "cli.change_timeout"
            };
            Err(CliError::new(rust_i18n::t!(key)))
        },
    )
    .await;
    if status.is_err() {
        let _ = child.kill();
        let _ = child.status().await;
    }
    status
}

#[derive(Default)]
struct PipeBuffer {
    bytes: Vec<u8>,
    overflowed: bool,
    error: Option<String>,
}

impl PipeBuffer {
    async fn read<R: AsyncRead + Unpin>(
        &mut self,
        pipe: Option<R>,
        progress: Option<Progress>,
        secrets: &[Secret],
    ) {
        let Some(mut pipe) = pipe else {
            return;
        };
        let mut line_start = 0;
        let mut chunk = [0_u8; 4096];
        loop {
            let count = match pipe.read(&mut chunk).await {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) => {
                    self.error = Some(error.to_string());
                    break;
                }
            };
            // Drain even on overflow. Do not assemble a second, unbounded
            // progress line or emit fragments of a redacted secret.
            let start = self.bytes.len();
            if self.overflowed || start + count > OUTPUT_LIMIT {
                self.overflowed = true;
                smol::future::yield_now().await;
                continue;
            }
            self.bytes.extend_from_slice(&chunk[..count]);
            if let Some(progress) = &progress {
                for end in (start..self.bytes.len()).filter(|&i| self.bytes[i] == b'\n') {
                    let text = String::from_utf8_lossy(&self.bytes[line_start..end]);
                    line_start = end + 1;
                    if let Some(message) = text.trim_end().strip_prefix(PROGRESS_PREFIX) {
                        progress(redact(message.to_owned(), secrets));
                    }
                }
            }
        }
    }

    /// Returns what the pipe produced. A daemon may keep the pipe open after
    /// the CLI exits; after the drain window the bytes read so far are the
    /// CLI's complete output.
    fn collect(self) -> CliResult<String> {
        if self.overflowed {
            return Err(CliError::new(rust_i18n::t!("cli.output_limit")));
        }
        if let Some(error) = self.error {
            return Err(CliError::new(error));
        }
        Ok(String::from_utf8(self.bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
    }
}

fn redact(mut value: String, secrets: &[Secret]) -> String {
    for secret in secrets.iter().filter(|secret| !secret.value.is_empty()) {
        if let Ok(encoded) = serde_json::to_string(&secret.value) {
            let encoded = encoded.trim_matches('"');
            if !encoded.is_empty() {
                value = value.replace(encoded, "<redacted>");
            }
        }
        value = value.replace(&secret.value, "<redacted>");
    }
    value
}

fn decode_error(errors: &str, output: &str, code: Option<i32>) -> CliError {
    for line in errors.lines().rev() {
        let Ok(envelope) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(error) = envelope.get("error") else {
            continue;
        };
        // Never fall back to free-form CLI text for a copyable diagnostic.
        let detail = error
            .get("diagnostic")
            .and_then(Value::as_str)
            .or_else(|| error.get("code").and_then(Value::as_str))
            .unwrap_or("command_failed")
            .to_owned();
        let reason = error
            .get("reason")
            .and_then(Value::as_str)
            // A newer CLI can report a reason this app cannot translate yet.
            .filter(|name| crate::ERROR_TEXT["error"]["reason"].get(*name).is_some())
            .unwrap_or("unknown");
        let summary = rust_i18n::t!(
            "error.summary",
            title = rust_i18n::t!(format!("error.reason.{reason}.title")),
            hint = rust_i18n::t!(format!("error.reason.{reason}.hint"))
        )
        .into_owned();
        let message = if cfg!(windows)
            && error
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(startup_task_access_denied)
        {
            // Preserve elevation and tray guidance without copying command output.
            rust_i18n::t!("panel.startup_access_denied").into_owned()
        } else {
            format!("{summary}\n{}: {detail}", rust_i18n::t!("error.details"))
        };
        return CliError {
            message,
            report: Some(ErrorReport { summary, detail }),
            committed: error.get("committed").and_then(Value::as_bool),
        };
    }
    let detail = if errors.trim().is_empty() {
        output
    } else {
        errors
    };
    CliError::new(rust_i18n::t!(
        "cli.exit_code",
        code = code.map_or_else(|| "?".to_owned(), |code| code.to_string()),
        detail = detail.trim()
    ))
}

#[cfg(windows)]
fn hide_console_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console_window(_: &mut Command) {}
