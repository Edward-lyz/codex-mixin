use anyhow::Context as _;
use std::fs;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::thread;
use std::time::Duration;

use codex_mixin::config::GatewayConfig;

use crate::cli::runtime::{
    DaemonMetadata, GatewayRecords, RuntimeMetadata, clean_stale_gateway_metadata,
    default_log_file_path, load_daemon_metadata, pid_is_running, read_records,
    replacement_bind_for_outdated_runtime, resolve_gateway_log_path, send_signal, try_read_records,
};

// A service manager also uses "start --log-file". Only a child launched by
// this supervisor owns a daemon record.
pub(super) const DAEMON_CHILD_ENV: &str = "CODEX_MIXIN_INTERNAL_DAEMON_CHILD";
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(100);
const GRACEFUL_STOP_ATTEMPTS: usize = 50;
const FORCED_STOP_ATTEMPTS: usize = 10;

fn live_records(
    records: &GatewayRecords,
) -> anyhow::Result<(Option<&DaemonMetadata>, Option<&RuntimeMetadata>)> {
    let mut daemon = records.daemon.as_ref();
    let mut runtime = records.runtime.as_ref();
    if let Some(record) = daemon
        && !pid_is_running(record.pid)?
    {
        daemon = None;
    }
    if let Some(record) = runtime
        && !pid_is_running(record.pid)?
    {
        runtime = None;
    }
    if let (Some(daemon), Some(runtime)) = (daemon, runtime)
        && daemon.pid != runtime.pid
    {
        anyhow::bail!(
            "conflicting live gateway metadata: daemon pid {}, runtime pid {}",
            daemon.pid,
            runtime.pid
        );
    }
    Ok((daemon, runtime))
}

pub(crate) fn start_daemon(
    bind: Option<SocketAddr>,
    log_file: Option<PathBuf>,
    config: &GatewayConfig,
    quiet: bool,
) -> anyhow::Result<()> {
    start_from_records(read_records()?, bind, log_file, config, quiet)
}

pub(super) fn start_from_records(
    records: GatewayRecords,
    bind: Option<SocketAddr>,
    log_file: Option<PathBuf>,
    config: &GatewayConfig,
    quiet: bool,
) -> anyhow::Result<()> {
    let (daemon, runtime) = live_records(&records)?;
    let requested_log_file = log_file.clone().unwrap_or_else(default_log_file_path);
    if let Some(runtime) = runtime {
        let requested_bind = bind.unwrap_or(config.bind);
        let outdated = replacement_bind_for_outdated_runtime(runtime, env!("CARGO_PKG_VERSION"));
        let log_changed = match daemon {
            Some(daemon) => requested_log_file != daemon.log_file,
            None => log_file.is_some(),
        };
        let kind = if daemon.is_some() {
            "daemon"
        } else {
            "foreground"
        };
        if outdated.is_none() && runtime.bind == requested_bind && !log_changed {
            if !quiet {
                println!(
                    "gateway {kind} already running: pid {}, bind {}",
                    runtime.pid, runtime.bind
                );
            }
            return Ok(());
        }
        if !quiet {
            if let Some(existing_bind) = outdated {
                println!(
                    "replacing gateway version {} with {} on {}",
                    runtime.version.as_deref().unwrap_or("unknown"),
                    env!("CARGO_PKG_VERSION"),
                    existing_bind
                );
            } else {
                println!(
                    "restarting gateway to apply current configuration on {}",
                    runtime.bind
                );
            }
        }
        // Stop the PID we evaluated, never a successor from a second snapshot.
        stop_recorded(&records, runtime.pid, kind, false, quiet)?;
    } else if let Some(daemon) = daemon {
        if !quiet {
            println!(
                "replacing gateway with missing runtime metadata on {}",
                daemon.bind
            );
        }
        stop_recorded(&records, daemon.pid, "daemon", false, quiet)?;
    }
    spawn_daemon(bind, requested_log_file, quiet)
}

/// An update may replace only the paired, live daemon we observed. Unlike
/// explicit start/ensure, missing ownership is never a reason to launch.
pub(super) fn stop_update_owner(records: &GatewayRecords) -> anyhow::Result<()> {
    let daemon = records
        .daemon
        .as_ref()
        .context("daemon changed during upgrade")?;
    anyhow::ensure!(
        records.has_managed_listener(daemon.pid)?,
        "daemon owner changed during upgrade"
    );
    stop_recorded(records, daemon.pid, "daemon", false, true)
}

pub(super) fn spawn_daemon(
    bind: Option<SocketAddr>,
    log_file: PathBuf,
    quiet: bool,
) -> anyhow::Result<()> {
    if let Some(parent) = log_file.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_file)?;
    let mut command = ProcessCommand::new(std::env::current_exe()?);
    command
        .arg("start")
        .arg("--log-file")
        .arg(&log_file)
        .env(DAEMON_CHILD_ENV, "1");
    // A saved/runtime endpoint is not an explicit CLI override. Let the child
    // retain automatic allocation, persistence, and managed-client updates.
    if let Some(bind) = bind {
        command.arg("--bind").arg(bind.to_string());
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    codex_mixin::platform::prepare_daemon_command(&mut command)?;
    let mut child = command.spawn()?;
    let pid = child.id();
    let mut actual_bind = None;
    for _ in 0..50 {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!(
                "gateway daemon exited immediately ({status}); inspect log: {}",
                log_file.display()
            );
        }
        if let Some(bind) =
            try_read_records()?.and_then(|records| records.published_child_bind(pid))
        {
            actual_bind = Some(bind);
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let bind = actual_bind.ok_or_else(|| {
        anyhow::anyhow!(
            "gateway daemon did not publish its endpoint within 5s; inspect log: {}",
            log_file.display()
        )
    })?;
    if !quiet {
        println!("gateway daemon started in background; terminal can be closed safely");
        println!("pid: {pid}");
        println!("bind: {bind}");
        println!("log: {}", log_file.display());
    }
    Ok(())
}

pub(crate) fn stop(force: bool) -> anyhow::Result<()> {
    let _control = super::handoff::controller()?;
    super::handoff::cancel()?;
    stop_with_output(read_records()?, force, false)
}

pub(super) fn stop_with_output(
    records: GatewayRecords,
    force: bool,
    quiet: bool,
) -> anyhow::Result<()> {
    let (daemon, runtime) = live_records(&records)?;
    if let Some(daemon) = daemon {
        return stop_recorded(&records, daemon.pid, "daemon", force, quiet);
    }
    if let Some(runtime) = runtime {
        return stop_recorded(&records, runtime.pid, "foreground", force, quiet);
    }
    let removed = clean_stale_gateway_metadata(None)?;
    if !quiet {
        if removed.is_empty() {
            println!("gateway is not recorded");
        } else {
            println!("removed stale gateway metadata: {}", removed.join(", "));
        }
    }
    Ok(())
}

fn stop_recorded(
    records: &GatewayRecords,
    pid: u32,
    process_kind: &str,
    force: bool,
    quiet: bool,
) -> anyhow::Result<()> {
    let graceful_attempts = if force { 0 } else { GRACEFUL_STOP_ATTEMPTS };
    let killed = terminate_process(records, pid, process_kind, quiet, graceful_attempts)?;
    // Recheck stale records only after the old listener has released its
    // locks. A new owner can already be serving at this point.
    clean_stale_gateway_metadata(Some(pid))?;
    if !quiet {
        let outcome = if killed { "killed" } else { "stopped" };
        println!("gateway {process_kind} {outcome}: pid {pid}");
    }
    Ok(())
}

fn terminate_process(
    records: &GatewayRecords,
    pid: u32,
    process_kind: &str,
    quiet: bool,
    graceful_attempts: usize,
) -> anyhow::Result<bool> {
    let managed = codex_mixin::platform::supports_listener_retirement_before_process_exit()
        && records.has_managed_listener(pid)?;
    records.ensure_current()?;
    send_signal(pid, "TERM")?;
    if wait_for_process_exit(pid, graceful_attempts)? {
        return Ok(false);
    }
    // A listener can drop its metadata before its PID disappears. After a
    // change, only observe the old PID: never signal a replacement.
    if let Err(error) = records.ensure_current() {
        if wait_for_process_exit(pid, FORCED_STOP_ATTEMPTS)? {
            return Ok(false);
        }
        if managed && crate::cli::runtime::managed_listener_retired()? {
            return Ok(false);
        }
        return Err(error);
    }
    send_signal(pid, "KILL")?;
    if !quiet {
        let reason = if graceful_attempts == 0 {
            "forced stop requested"
        } else {
            "did not stop within 5s"
        };
        println!("gateway {process_kind} {reason}. Sent SIGKILL to pid {pid}");
    }
    anyhow::ensure!(
        wait_for_process_exit(pid, FORCED_STOP_ATTEMPTS)?,
        "gateway {process_kind} did not exit within 1s after SIGKILL: pid {pid}"
    );
    Ok(true)
}

fn wait_for_process_exit(pid: u32, attempts: usize) -> anyhow::Result<bool> {
    for _ in 0..attempts {
        if !pid_is_running(pid)? {
            return Ok(true);
        }
        thread::sleep(STOP_POLL_INTERVAL);
    }
    Ok(!pid_is_running(pid)?)
}

pub(crate) async fn restart(
    bind: Option<SocketAddr>,
    log_file: Option<PathBuf>,
    quiet: bool,
) -> anyhow::Result<()> {
    super::blocking(move || {
        stop_with_output(read_records()?, false, quiet)?;
        // The stop may overlap another start. Let the new child compete for
        // ownership without treating the winner as another replacement target.
        spawn_daemon(bind, log_file.unwrap_or_else(default_log_file_path), quiet)
    })
    .await
}

pub(crate) fn logs(lines: usize, follow: bool) -> anyhow::Result<()> {
    // A relative daemon log predates `--log-file` being made absolute, and
    // `service logs` has always read it from the current directory. Only
    // doctor must refuse it, because a report runs from an arbitrary working
    // directory and would attribute an unrelated file to the gateway.
    let log_file = match load_daemon_metadata()? {
        Some(daemon) => daemon.log_file,
        None => {
            resolve_gateway_log_path(load_daemon_metadata)?.unwrap_or_else(default_log_file_path)
        }
    };
    if !log_file.exists() {
        anyhow::bail!("log file does not exist: {}", log_file.display());
    }
    let (recent, mut offset) = read_last_lines(&log_file, lines)?;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&recent)?;
    stdout.flush()?;
    if !follow {
        return Ok(());
    }
    drop(stdout);
    loop {
        let length = fs::metadata(&log_file)?.len();
        if length < offset {
            // The log rotated; follow the new file from its start.
            offset = 0;
        }
        if length > offset {
            let mut file = fs::File::open(&log_file)?;
            file.seek(SeekFrom::Start(offset))?;
            let copied = std::io::copy(&mut file.take(length - offset), &mut std::io::stdout())?;
            offset += copied;
        }
        thread::sleep(LOG_FOLLOW_INTERVAL);
    }
}

const LOG_FOLLOW_INTERVAL: Duration = Duration::from_millis(250);
const LOG_TAIL_CHUNK: u64 = 64 * 1024;

/// Read the last `lines` lines of a file without loading the whole file, and
/// return them with the file length they end at.
fn read_last_lines(path: &Path, lines: usize) -> anyhow::Result<(Vec<u8>, u64)> {
    let mut file = fs::File::open(path)?;
    let length = file.metadata()?.len();
    let mut start = length;
    let mut tail = Vec::new();
    while start > 0 {
        let chunk = LOG_TAIL_CHUNK.min(start);
        start -= chunk;
        file.seek(SeekFrom::Start(start))?;
        let mut buffer = vec![0; usize::try_from(chunk)?];
        file.read_exact(&mut buffer)?;
        buffer.extend_from_slice(&tail);
        tail = buffer;
        let body = tail.strip_suffix(b"\n").unwrap_or(&tail);
        if memchr::memchr_iter(b'\n', body).count() >= lines {
            break;
        }
    }
    let body = tail.strip_suffix(b"\n").unwrap_or(&tail);
    let cut = memchr::memrchr_iter(b'\n', body)
        .nth(lines.saturating_sub(1))
        .filter(|_| lines > 0)
        .map_or(if lines == 0 { tail.len() } else { 0 }, |index| index + 1);
    Ok((tail.split_off(cut), length))
}
