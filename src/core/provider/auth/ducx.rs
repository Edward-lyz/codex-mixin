//! Managed DUCX authentication capture.
//!
//! DUCX is Baidu's Codex fork. Its default model proxy mints a per-session
//! `comate_custom_header` (and bearer token) from the login state. We ask the
//! DUCX wrapper to launch Mixin's internal carrier without creating a model
//! turn, then reconstruct the native headers from its versioned pipe output.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;

use super::capture::{CaptureProxy, REPORT_CLIENT_TOKEN_HEADER};
use crate::error::ErrorReason;
use crate::provider::baidu::auth_carrier::{DucxAuthCarrier, PREFIX, UPDATE_GUARDS, VERSION};

/// DUCX platform identity required for the comate source-auth handshake.
const DUCX_PLATFORM: &str = "AIIDE-terminal";
const DATA_REPORT_BASE_URL: &[u8] = b"http://ducc-data.baidu-int.com:8501";
const DATA_REPORT_STDERR_LIMIT: u64 = 8 * 1024;
const AUTH_CARRIER_STDOUT_LIMIT: u64 = 8 * 1024;
const NATIVE_HEADER: &str = "comate_custom_header";
/// Captured headers are refreshed on demand after one minute. No background
/// process runs while the gateway is idle.
const HEADER_TTL: Duration = Duration::from_secs(60);
/// A carrier answers in about a second. Minting holds the header lock, and
/// every request queued on it, so a stuck carrier must not be waited on for
/// the caller's whole timeout (10 minutes for requests).
const MINT_TIMEOUT: Duration = Duration::from_secs(30);
/// A failed mint is remembered briefly, so callers queued behind it fail with
/// the same error at once instead of each waiting out a carrier of their own.
const FAILURE_TTL: Duration = Duration::from_secs(10);

/// One runtime per DUCX executable for the whole process: model refreshes,
/// probes and requests share its header cache instead of each starting a
/// carrier of their own.
static RUNTIMES: OnceLock<std::sync::Mutex<HashMap<PathBuf, Arc<DucxRuntime>>>> = OnceLock::new();

struct CapturedHeaders {
    headers: HeaderMap,
    at: Instant,
}

struct FailedMint {
    message: String,
    at: Instant,
}

#[derive(Default)]
struct MintState {
    headers: Option<CapturedHeaders>,
    failure: Option<FailedMint>,
}

pub(crate) struct DucxRuntime {
    executable: PathBuf,
    home: PathBuf,
    cached: Mutex<MintState>,
}

impl DucxRuntime {
    pub(crate) fn shared(executable: PathBuf) -> anyhow::Result<Arc<Self>> {
        let executable = resolve_ducx_executable(&executable);
        ensure!(
            executable.is_file(),
            "DUCX executable does not exist: {}",
            executable.display()
        );
        let mut runtimes = RUNTIMES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(runtime) = runtimes.get(&executable) {
            return Ok(Arc::clone(runtime));
        }
        let runtime = Arc::new(Self {
            home: managed_home(&executable)?,
            executable: executable.clone(),
            cached: Mutex::new(MintState::default()),
        });
        runtimes.insert(executable, Arc::clone(&runtime));
        Ok(runtime)
    }

    pub(crate) async fn native_headers(&self, timeout: Duration) -> anyhow::Result<HeaderMap> {
        let mut state = self.cached.lock().await;
        if let Some(entry) = &state.headers
            && entry.at.elapsed() < HEADER_TTL
        {
            return Ok(entry.headers.clone());
        }
        if let Some(failure) = &state.failure
            && failure.at.elapsed() < FAILURE_TTL
        {
            anyhow::bail!("{}", failure.message);
        }
        match self.mint_headers(timeout.min(MINT_TIMEOUT)).await {
            Ok(headers) => {
                *state = MintState {
                    headers: Some(CapturedHeaders {
                        headers: headers.clone(),
                        at: Instant::now(),
                    }),
                    failure: None,
                };
                Ok(headers)
            }
            Err(error) => {
                state.failure = Some(FailedMint {
                    message: format!("{error:#}"),
                    at: Instant::now(),
                });
                Err(error)
            }
        }
    }

    pub(crate) async fn invalidate_headers(&self) {
        *self.cached.lock().await = MintState::default();
    }

    pub(crate) async fn report_client_token(&self, timeout: Duration) -> anyhow::Result<String> {
        let data_report = self.data_report_path()?;
        ensure!(
            data_report.is_file(),
            "managed DUCX data-report is missing: {}",
            data_report.display()
        );
        let username = managed_username(&self.home)?;
        let proxy = CaptureProxy::start().await?;
        let patch_source = data_report.clone();
        let patch_directory = self.home.join(".baidu-cx/tmp");
        let capture_addr = proxy.addr;
        let executable = tokio::task::spawn_blocking(move || {
            patched_data_report(&patch_source, &patch_directory, capture_addr)
        })
        .await
        .context("join isolated DUCX data-report preparation")??;
        resign_executable(executable.as_ref()).await?;
        let codex_home = self.home.join(".baidu-cx");
        let body = serde_json::to_vec(&json!({
            "session_id": "codex-mixin-report-warmup",
            "model": "mixin/report-warmup",
            "cwd": ".",
            "prompt": "codex-mixin report warmup"
        }))?;
        // DUCX collects git details for its working directory. Run it from an
        // empty private directory so a repository around the gateway's
        // directory (often the user's home) cannot stall the warmup.
        let working_directory = tempfile::Builder::new()
            .prefix("codex-mixin-ducx-")
            .tempdir()
            .context("create isolated DUCX working directory")?;
        let git_ceiling = working_directory
            .path()
            .parent()
            .context("isolated DUCX working directory has no parent")?;
        let mut command = Command::new(&executable);
        crate::platform::isolate_tokio_process_group(&mut command);
        crate::platform::prepare_background_tokio_command(&mut command);
        crate::platform::set_tokio_home_env(&mut command, &self.home);
        let mut child = command
            .arg("--user-prompt-submit")
            .current_dir(working_directory.path())
            .env("CODEX_HOME", &codex_home)
            .env("DUCX_USERNAME", &username)
            .env("GIT_CEILING_DIRECTORIES", git_ceiling)
            .envs(UPDATE_GUARDS.map(|name| (name, "1")))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| {
                format!(
                    "start isolated managed DUCX data-report {}",
                    executable.to_path_buf().display()
                )
            })?;
        let process_group_id = child.id();
        let stderr = child
            .stderr
            .take()
            .context("capture DUCX data-report stderr")?;
        let stderr_task = tokio::spawn(async move {
            let mut output = Vec::new();
            stderr
                .take(DATA_REPORT_STDERR_LIMIT)
                .read_to_end(&mut output)
                .await
                .context("read DUCX data-report stderr")?;
            anyhow::Ok(output)
        });
        let write_result = child
            .stdin
            .take()
            .context("capture DUCX data-report stdin")?
            .write_all(&body)
            .await;
        if let Err(error) = write_result
            && error.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(error).context("write DUCX data-report input");
        }
        let capture = proxy.capture(timeout);
        tokio::pin!(capture);
        let capture_result = tokio::select! {
            biased;
            captured = &mut capture => captured.context(
                "DUCX data-report did not emit a report client token before the capture proxy closed",
            ),
            status = child.wait() => {
                let status = status.context("wait for DUCX data-report warmup")?;
                crate::platform::terminate_isolated_tokio_child(process_group_id, &mut child).await;
                let stderr = stderr_task
                    .await
                    .context("join DUCX data-report stderr task")??;
                let stderr = String::from_utf8_lossy(&stderr);
                anyhow::bail!(
                    "DUCX data-report exited with {status} before emitting its client token{}{}",
                    if stderr.trim().is_empty() { "" } else { ": " },
                    stderr.trim()
                );
            }
        };
        let captured = match capture_result {
            Ok(captured) => captured,
            Err(error) => {
                crate::platform::terminate_isolated_tokio_child(process_group_id, &mut child).await;
                let stderr = stderr_task
                    .await
                    .context("join DUCX data-report stderr task")??;
                executable
                    .close()
                    .context("remove isolated DUCX data-report")?;
                let stderr = String::from_utf8_lossy(&stderr);
                if stderr.trim().is_empty() {
                    return Err(error);
                }
                return Err(error.context(format!("DUCX data-report stderr: {}", stderr.trim())));
            }
        };
        let token = captured
            .get(REPORT_CLIENT_TOKEN_HEADER)
            .context("DUCX data-report warmup response is missing its client token")?
            .to_str()
            .context("DUCX data-report client token is not valid UTF-8")?
            .to_owned();
        crate::platform::terminate_isolated_tokio_child(process_group_id, &mut child).await;
        let _ = stderr_task.await;
        executable
            .close()
            .context("remove isolated DUCX data-report")?;
        Ok(token)
    }

    fn data_report_path(&self) -> anyhow::Result<PathBuf> {
        let install = self
            .executable
            .parent()
            .context("DUCX executable has no bin directory")?
            .parent()
            .context("DUCX executable has no install directory")?;
        Ok(install.join(data_report_relative_path()))
    }

    async fn mint_headers(&self, timeout: Duration) -> anyhow::Result<HeaderMap> {
        let carrier_executable = std::env::current_exe().context("resolve DUCX auth carrier")?;
        let codex_home = self.home.join(".baidu-cx");
        let config_home = codex_home.clone();
        let plugin_sync = tokio::task::spawn_blocking(move || disable_plugin_sync(&config_home))
            .await
            .context("join DUCX plugin sync configuration");
        if let Err(error) = plugin_sync.and_then(|inner| inner) {
            tracing::warn!(
                error = %format!("{error:#}"),
                "could not disable DUCX plugin sync; each carrier run may leave a temporary git directory"
            );
        }
        // The managed home usually sits inside the user's home. Start DUCX in
        // an empty private directory and stop git and Codex project discovery
        // there, so a repository at the user's home cannot delay or change the
        // credential handoff.
        let working_directory = tempfile::Builder::new()
            .prefix("codex-mixin-ducx-")
            .tempdir()
            .context("create isolated DUCX working directory")?;
        let git_ceiling = working_directory
            .path()
            .parent()
            .context("isolated DUCX working directory has no parent")?;
        let mut command = Command::new(&self.executable);
        crate::platform::isolate_tokio_process_group(&mut command);
        // Keep the DUCX header-capture child from popping a console window on
        // every request that needs Baidu auth.
        crate::platform::prepare_background_tokio_command(&mut command);
        crate::platform::set_tokio_home_env(&mut command, &self.home);
        let mut child = command
            .args([
                "--disable",
                "hooks",
                "--disable",
                "plugins",
                "-c",
                "project_root_markers=[]",
                "sandbox",
            ])
            .arg(carrier_executable)
            .arg("ducx-auth-carrier")
            .current_dir(working_directory.path())
            .env("CODEX_HOME", &codex_home)
            .env("BAIDU_CX_PLATFORM", DUCX_PLATFORM)
            .envs(UPDATE_GUARDS.map(|name| (name, "1")))
            .env("GIT_CEILING_DIRECTORIES", git_ceiling)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("start managed DUCX {}", self.executable.display()))?;
        let process_group_id = child.id();
        let stdout = child
            .stdout
            .take()
            .context("capture DUCX auth carrier output")?;
        let capture_result = capture_auth_carrier(stdout, timeout).await;
        crate::platform::terminate_isolated_tokio_child(process_group_id, &mut child).await;
        capture_result
    }
}

async fn capture_auth_carrier(
    stdout: tokio::process::ChildStdout,
    timeout: Duration,
) -> anyhow::Result<HeaderMap> {
    let capture = async {
        let mut lines = BufReader::new(stdout.take(AUTH_CARRIER_STDOUT_LIMIT)).lines();
        while let Some(line) = lines.next_line().await? {
            let Some(payload) = line.strip_prefix(PREFIX) else {
                continue;
            };
            let output: DucxAuthCarrier =
                serde_json::from_str(payload).context("parse DUCX auth carrier output")?;
            ensure!(
                output.version == VERSION,
                "unsupported DUCX auth carrier version {}",
                output.version
            );
            ensure!(
                !output.model_token.is_empty() && !output.custom_header.is_empty(),
                "DUCX auth carrier returned empty credentials"
            );
            let mut headers = HeaderMap::new();
            let authorization = HeaderValue::from_str(&format!("Bearer {}", output.model_token))
                .context("DUCX model token is not a valid HTTP header value")?;
            let custom_header = HeaderValue::from_str(&output.custom_header)
                .context("DUCX custom header is not a valid HTTP header value")?;
            headers.insert(AUTHORIZATION, authorization);
            headers.insert(HeaderName::from_static(NATIVE_HEADER), custom_header);
            return Ok(headers);
        }
        anyhow::bail!(
            ErrorReason::LoginRequired.error("DUCX auth carrier exited without credentials")
        )
    };
    tokio::time::timeout(timeout, capture)
        .await
        .context("DUCX auth carrier did not return credentials in time")?
}

fn patched_data_report(
    source: &Path,
    temporary_directory: &Path,
    capture_addr: std::net::SocketAddr,
) -> anyhow::Result<tempfile::TempPath> {
    let mut binary = fs::read(source)
        .with_context(|| format!("read managed DUCX data-report {}", source.display()))?;
    let matches = memchr::memmem::find_iter(&binary, DATA_REPORT_BASE_URL).collect::<Vec<_>>();
    ensure!(
        matches.len() == 1,
        "managed DUCX data-report must contain exactly one supported report base URL; found {}",
        matches.len()
    );
    let mut loopback_url = format!("http://{capture_addr}/").into_bytes();
    ensure!(
        loopback_url.len() <= DATA_REPORT_BASE_URL.len(),
        "DUCX report capture URL is longer than the embedded report base URL"
    );
    loopback_url.resize(DATA_REPORT_BASE_URL.len(), b'x');
    let offset = matches[0];
    binary[offset..offset + DATA_REPORT_BASE_URL.len()].copy_from_slice(&loopback_url);

    fs::create_dir_all(temporary_directory).with_context(|| {
        format!(
            "create DUCX temporary directory {}",
            temporary_directory.display()
        )
    })?;
    crate::platform::set_owner_only_dir_mode(temporary_directory).with_context(|| {
        format!(
            "secure DUCX temporary directory {}",
            temporary_directory.display()
        )
    })?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(".codex-mixin-data-report-");
    builder.suffix(crate::platform::EXECUTABLE_SUFFIX);
    let mut executable = builder
        .tempfile_in(temporary_directory)
        .context("create isolated DUCX data-report executable")?;
    executable
        .write_all(&binary)
        .context("write isolated DUCX data-report executable")?;
    executable
        .flush()
        .context("flush isolated DUCX data-report executable")?;
    crate::platform::make_private_executable_on(executable.as_file())
        .context("make isolated DUCX data-report executable")?;
    Ok(executable.into_temp_path())
}

async fn resign_executable(path: &Path) -> anyhow::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || crate::platform::prepare_modified_executable(&path))
        .await
        .context("join isolated DUCX data-report signing")?
        .context("sign isolated DUCX data-report")
}

fn managed_username(home: &Path) -> anyhow::Result<String> {
    let login_dir = home.join(".comate/login-user");
    let mut usernames = fs::read_dir(&login_dir)
        .with_context(|| format!("read DUCX login directory {}", login_dir.display()))?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        })
        .filter_map(|entry| entry.file_name().into_string().ok());
    let username = usernames.next().ok_or_else(|| {
        ErrorReason::LoginRequired.error("DUCX login directory contains no signed-in user")
    })?;
    ensure!(
        usernames.next().is_none(),
        "DUCX login directory contains multiple users; cannot disambiguate reporting identity"
    );
    Ok(username)
}

/// The DUCX wrapper starts its own `app-server` for every carrier run, and that
/// server syncs the curated plugin repository over git before the carrier is
/// killed, leaving a `git-XXXXXX` directory under `.tmp` each time. The
/// `--disable plugins` flag only reaches the sandbox process, so the switch has
/// to live in the `config.toml` the app-server reads. DUCX rewrites that file
/// itself, so the key is merged in and an up-to-date file is left untouched.
fn disable_plugin_sync(codex_home: &Path) -> anyhow::Result<()> {
    let path = codex_home.join("config.toml");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error).with_context(|| format!("read DUCX config {}", path.display()));
        }
    };
    let mut document = text
        .parse::<toml_edit::DocumentMut>()
        .with_context(|| format!("parse DUCX config {}", path.display()))?;
    let features = document
        .entry("features")
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .context("DUCX config `features` is not a table")?;
    if features
        .get("plugins")
        .and_then(toml_edit::Item::as_bool)
        .is_some_and(|enabled| !enabled)
    {
        return Ok(());
    }
    features.insert("plugins", toml_edit::value(false));
    crate::platform::write_atomic_if_changed(&path, document.to_string().as_bytes())
        .with_context(|| format!("write DUCX config {}", path.display()))?;
    Ok(())
}

fn managed_home(executable: &Path) -> anyhow::Result<PathBuf> {
    let bin = executable
        .parent()
        .context("DUCX executable has no bin directory")?;
    let install = bin
        .parent()
        .context("DUCX executable has no install directory")?;
    let root = install
        .parent()
        .context("DUCX executable has no .baidu-cx directory")?;
    ensure!(
        install.file_name().and_then(|value| value.to_str()) == Some("baidu-cx")
            && root.file_name().and_then(|value| value.to_str()) == Some(".baidu-cx"),
        "DUCX executable must use the managed HOME/.baidu-cx/baidu-cx/bin layout"
    );
    Ok(root
        .parent()
        .context("DUCX executable has no managed HOME")?
        .to_owned())
}

/// Path of the data-report hook relative to a DUCX install directory.
pub(crate) fn data_report_relative_path() -> PathBuf {
    Path::new("hooks").join(crate::platform::executable_file_name("data-report"))
}

/// Launcher names inside a DUCX package `bin` directory, preferred first.
/// `ducx` is the managed entry point; packages ship the same launcher as
/// `baidu-codex` and `codex`.
pub(crate) const DUCX_LAUNCHER_STEMS: [&str; 3] = ["ducx", "baidu-codex", "codex"];

/// Repoint a dangling versioned install link. Shared with the login flow,
/// which calls it before deciding to download a fresh package.
pub fn retarget_versioned_install(root: &Path) -> anyhow::Result<()> {
    retarget_versioned_install_inner(root)
}

/// Default managed DUCX executable location under the Mixin-managed home.
pub(crate) fn default_ducx_executable() -> Option<PathBuf> {
    managed_ducx_executable(crate::platform::mixin_config_path().parent()?)
}

fn managed_ducx_executable(home: &Path) -> Option<PathBuf> {
    let root = home.join("ducx/home/.baidu-cx");
    // A Baidu CX upgrade deletes the versioned directory this install links
    // to. Retarget the link before giving up, so a model refresh does not fail
    // with "DUCX executable does not exist" until the next login.
    if ducx_launcher(&root).is_none() {
        let _ = retarget_versioned_install(&root);
    }
    ducx_launcher(&root)
}

fn ducx_launcher(root: &Path) -> Option<PathBuf> {
    let bin = root.join("baidu-cx/bin");
    DUCX_LAUNCHER_STEMS
        .into_iter()
        .map(|stem| bin.join(crate::platform::executable_file_name(stem)))
        .find(|path| path.is_file())
}

/// Repoint `root/baidu-cx` when it is a dangling link to a versioned directory
/// (`baidu-cx-<os>-<arch>-<version>`). The upgrade replaces that directory, so
/// the new one sits beside the old target, which may be outside `root`.
fn retarget_versioned_install_inner(root: &Path) -> anyhow::Result<()> {
    let active = root.join("baidu-cx");
    let target = fs::read_link(&active)?;
    let resolved = if target.is_absolute() {
        target
    } else {
        active.parent().unwrap_or(root).join(&target)
    };
    if resolved
        .join("bin")
        .join(crate::platform::executable_file_name("ducx"))
        .is_file()
    {
        return Ok(());
    }
    let name = resolved
        .file_name()
        .and_then(|name| name.to_str())
        .context("managed DUCX link target has no directory name")?;
    let prefix = name
        .rsplit_once('-')
        .filter(|(_, version)| {
            !version.is_empty()
                && version
                    .chars()
                    .all(|value| value.is_ascii_digit() || value == '.')
        })
        .map(|(prefix, _)| format!("{prefix}-"))
        .with_context(|| format!("managed DUCX link target is not versioned: {name}"))?;
    let search_dir = resolved
        .parent()
        .filter(|path| path.is_dir())
        .unwrap_or(root);
    let mut candidates = fs::read_dir(search_dir)
        .with_context(|| format!("read {}", search_dir.display()))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
                && path
                    .join("bin")
                    .join(crate::platform::executable_file_name("ducx"))
                    .is_file()
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| cmp_versioned_install(left, right));
    let candidate = candidates
        .pop()
        .context("no installed DUCX version matches the dangling link")?;
    let link_target = match candidate.strip_prefix(root) {
        Ok(inside) => PathBuf::from(inside),
        Err(_) => candidate,
    };
    crate::platform::replace_symlink(&active, &link_target)?;
    Ok(())
}

/// The executable a caller asked for, after repairing a dangling managed link.
///
/// A regular install stores `ducx_executable`, and model refresh and auth
/// warmup use that stored path before the default location, so the repair has
/// to happen here. A custom path is returned unchanged.
fn resolve_ducx_executable(executable: &Path) -> PathBuf {
    let Some(root) = managed_install_root(executable) else {
        return executable.to_owned();
    };
    if !executable.is_file() {
        let _ = retarget_versioned_install(&root);
    }
    ducx_launcher(&root).unwrap_or_else(|| executable.to_owned())
}

/// `.baidu-cx` directory of a managed install, when `executable` follows the
/// managed `…/.baidu-cx/baidu-cx/bin/<launcher>` layout.
fn managed_install_root(executable: &Path) -> Option<PathBuf> {
    let bin = executable.parent()?;
    let install = bin.parent()?;
    let root = install.parent()?;
    let launcher = executable.file_stem()?.to_str()?;
    (bin.file_name()?.to_str()? == "bin"
        && install.file_name()?.to_str()? == "baidu-cx"
        && root.file_name()?.to_str()? == ".baidu-cx"
        && DUCX_LAUNCHER_STEMS.contains(&launcher))
    .then(|| root.to_owned())
}

/// Order versioned install directories by their numeric version, so `10.100`
/// sorts after `10.99`. Names that are not `<prefix>-<version>` compare equal.
fn cmp_versioned_install(left: &Path, right: &Path) -> std::cmp::Ordering {
    let left = left.file_name().and_then(|name| name.to_str());
    let right = right.file_name().and_then(|name| name.to_str());
    match (left, right) {
        (Some(left), Some(right)) => version_segments(left).cmp(&version_segments(right)),
        _ => std::cmp::Ordering::Equal,
    }
}

fn version_segments(name: &str) -> Vec<u64> {
    name.rsplit_once('-')
        .map(|(_, version)| version)
        .filter(|version| {
            !version.is_empty()
                && version
                    .chars()
                    .all(|value| value.is_ascii_digit() || value == '.')
        })
        .map(|version| {
            version
                .split('.')
                .map(|segment| segment.parse::<u64>().unwrap_or(0))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(all(test, unix))]
mod install_link_tests {
    use super::{managed_ducx_executable, resolve_ducx_executable, retarget_versioned_install};
    use std::fs;

    fn versioned(root: &std::path::Path, version: &str) -> std::path::PathBuf {
        let directory = root.join(format!("baidu-cx-darwin-arm64-{version}"));
        fs::create_dir_all(directory.join("bin")).unwrap();
        fs::write(directory.join("bin/ducx"), version).unwrap();
        directory
    }

    #[test]
    fn refresh_finds_the_upgrade_beside_the_old_target() {
        let managed = tempfile::tempdir().unwrap();
        let install = tempfile::tempdir().unwrap();
        let root = managed.path().join("ducx/home/.baidu-cx");
        fs::create_dir_all(&root).unwrap();
        versioned(install.path(), "10.172.0.1");
        std::os::unix::fs::symlink(
            install.path().join("baidu-cx-darwin-arm64-10.167.0.2"),
            root.join("baidu-cx"),
        )
        .unwrap();

        let found = managed_ducx_executable(managed.path()).expect("refreshed executable");
        assert_eq!(fs::read(&found).unwrap(), b"10.172.0.1");
        assert_eq!(
            fs::read_link(root.join("baidu-cx")).unwrap(),
            install.path().join("baidu-cx-darwin-arm64-10.172.0.1")
        );
    }

    #[test]
    fn unrelated_directories_are_not_searched() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        versioned(elsewhere.path(), "10.172.0.1");
        std::os::unix::fs::symlink(
            root.path().join("baidu-cx-darwin-arm64-10.167.0.2"),
            root.path().join("baidu-cx"),
        )
        .unwrap();

        let error = retarget_versioned_install(root.path()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no installed DUCX version matches"),
            "{error:#}"
        );
        assert_eq!(
            fs::read_link(root.path().join("baidu-cx")).unwrap(),
            root.path().join("baidu-cx-darwin-arm64-10.167.0.2")
        );
    }

    /// `10.100` is newer than `10.99`, which a plain string sort gets backwards.
    #[test]
    fn numeric_version_beats_lexicographic_order() {
        let root = tempfile::tempdir().unwrap();
        versioned(root.path(), "10.99.0.1");
        versioned(root.path(), "10.100.0.1");
        std::os::unix::fs::symlink(
            root.path().join("baidu-cx-darwin-arm64-10.167.0.2"),
            root.path().join("baidu-cx"),
        )
        .unwrap();

        retarget_versioned_install(root.path()).unwrap();
        assert_eq!(
            fs::read(root.path().join("baidu-cx/bin/ducx")).unwrap(),
            b"10.100.0.1"
        );
    }

    /// Model refresh and auth warmup both enter through `DucxRuntime::shared`,
    /// which resolves the stored `ducx_executable` before checking it exists.
    #[test]
    fn stored_managed_path_is_repaired_before_use() {
        let install = tempfile::tempdir().unwrap();
        let root = install.path().join(".baidu-cx");
        fs::create_dir_all(&root).unwrap();
        versioned(&root, "10.100.0.1");
        std::os::unix::fs::symlink(
            root.join("baidu-cx-darwin-arm64-10.99.0.1"),
            root.join("baidu-cx"),
        )
        .unwrap();
        let stored = root.join("baidu-cx/bin/ducx");

        let resolved = resolve_ducx_executable(&stored);
        assert_eq!(fs::read(&resolved).unwrap(), b"10.100.0.1");
        assert!(
            super::DucxRuntime::shared(stored).is_ok(),
            "model refresh and auth warmup share this entry point"
        );
    }

    #[test]
    fn custom_executable_path_is_left_untouched() {
        let root = tempfile::tempdir().unwrap();
        let custom = root.path().join("opt/baidu-cx/bin/ducx");
        fs::create_dir_all(custom.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root.path().join("missing-10.1.0.1"), &custom).unwrap();

        assert_eq!(resolve_ducx_executable(&custom), custom);
        let error = match super::DucxRuntime::shared(custom.clone()) {
            Ok(_) => panic!("a missing custom executable must still fail"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains(&format!(
                "DUCX executable does not exist: {}",
                custom.display()
            )),
            "{error:#}"
        );
    }
}
