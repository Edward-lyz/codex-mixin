use std::process::{Command, Stdio};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn prepare_background_command(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

pub fn prepare_background_tokio_command(command: &mut tokio::process::Command) {
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    #[cfg(not(windows))]
    let _ = command;
}

/// Clear inherited environment variables before launching an external plugin
/// process and forward only a minimal non-secret runtime allowlist.
pub fn apply_safe_plugin_env(command: &mut tokio::process::Command) {
    const SAFE_ENV_KEYS: &[&str] = &[
        "PATH",
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "TMPDIR",
        "TEMP",
        "TMP",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TZ",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "XDG_DATA_HOME",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "LOCALAPPDATA",
        "APPDATA",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
    ];
    command.env_clear();
    for key in SAFE_ENV_KEYS {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
}

/// Reject environment variable names that hijack OS loaders, shells, or home
/// directories when launching a plugin-managed agent session.
pub fn is_forbidden_agent_launch_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || matches!(
            upper.as_str(),
            "PATH"
                | "HOME"
                | "USERPROFILE"
                | "SHELL"
                | "COMSPEC"
                | "IFS"
                | "NODE_OPTIONS"
                | "NODE_EXTRA_CA_CERTS"
                | "SSL_CERT_FILE"
                | "RUSTC_WRAPPER"
                | "ENV"
                | "BASH_ENV"
                | "ZDOTDIR"
                | "PROMPT_COMMAND"
                | "PYTHONPATH"
                | "PYTHONSTARTUP"
                | "PERL5OPT"
                | "RUBYOPT"
                | "JAVA_TOOL_OPTIONS"
                | "_JAVA_OPTIONS"
                | "XDG_CONFIG_HOME"
                | "XDG_DATA_HOME"
                | "APPDATA"
                | "LOCALAPPDATA"
                | "CODEX_GATEWAY_CONFIG"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "ALL_PROXY"
        )
}

/// Route an interactive child's stdout to the caller's stderr while reserving
/// the caller's stdout for structured output.
pub fn interactive_output_to_stderr(command: &mut tokio::process::Command) -> std::io::Result<()> {
    #[cfg(unix)]
    let stderr = {
        use std::os::fd::AsFd;
        std::io::stderr().as_fd().try_clone_to_owned()?
    };
    #[cfg(windows)]
    let stderr = {
        use std::os::windows::io::AsHandle;
        std::io::stderr().as_handle().try_clone_to_owned()?
    };
    command.stdout(Stdio::from(stderr));
    Ok(())
}

pub fn prepare_daemon_command(command: &mut Command) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        // The CLI daemon inherits its parent's environment. Match the launchd
        // and desktop libmalloc opt-in unless explicitly set or removed.
        const MALLOC_SPACE_EFFICIENT: &str = "MallocSpaceEfficient";
        if std::env::var_os(MALLOC_SPACE_EFFICIENT).is_none()
            && !command
                .get_envs()
                .any(|(key, _)| key == MALLOC_SPACE_EFFICIENT)
        {
            command.env(MALLOC_SPACE_EFFICIENT, "1");
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        use win_handles_sys::{HandleFlags, set_handle_information};

        // Rust's stable Command inherits all inheritable handles, including
        // the CLI's original pipes even when the daemon's stdio is null.
        // Keep those pipes owned by the CLI so its caller can observe EOF.
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let stderr = std::io::stderr();
        if !stdin.as_raw_handle().is_null() && stdin.as_raw_handle() as isize != -1 {
            set_handle_information(&stdin, HandleFlags::INHERIT, HandleFlags::NONE)?;
        }
        if !stdout.as_raw_handle().is_null() && stdout.as_raw_handle() as isize != -1 {
            set_handle_information(&stdout, HandleFlags::INHERIT, HandleFlags::NONE)?;
        }
        if !stderr.as_raw_handle().is_null() && stderr.as_raw_handle() as isize != -1 {
            set_handle_information(&stderr, HandleFlags::INHERIT, HandleFlags::NONE)?;
        }

        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    Ok(())
}

/// Whether shutdown may be verified from the retired listener's lifecycle
/// locks and metadata even while the old process remains alive.
pub const fn supports_listener_retirement_before_process_exit() -> bool {
    cfg!(target_os = "linux")
}

pub fn pid_is_running(pid: u32, expected_image_name: &str) -> std::io::Result<bool> {
    #[cfg(windows)]
    return windows_pid_is_running(pid, Some(expected_image_name));
    #[cfg(not(windows))]
    {
        let _ = expected_image_name;
        let alive = Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success();
        #[cfg(target_os = "linux")]
        if alive && linux_pid_has_exited(pid) {
            return Ok(false);
        }
        Ok(alive)
    }
}

// kill -0 also succeeds for exited children that have not been reaped.
// A pidfd reports exit of the whole process, not just its group leader.
#[cfg(target_os = "linux")]
fn linux_pid_has_exited(pid: u32) -> bool {
    use rustix::process::{Pid, PidfdFlags, pidfd_open};

    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    pidfd_reports_exit(pidfd_open(pid, PidfdFlags::empty()))
}

#[cfg(target_os = "linux")]
fn pidfd_reports_exit(fd: rustix::io::Result<std::os::fd::OwnedFd>) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    // Older kernels, restricted hosts and a PID which just disappeared all
    // retain the platform's existing kill -0 result until the next probe.
    let Ok(fd) = fd else { return false };
    let mut pollfd = [PollFd::new(&fd, PollFlags::IN)];
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    matches!(poll(&mut pollfd, Some(&now)), Ok(1)) && pollfd[0].revents().contains(PollFlags::IN)
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn unavailable_pidfd_does_not_prove_a_live_probe_exited() {
    use rustix::io::Errno;

    for error in [Errno::NOSYS, Errno::PERM, Errno::ACCESS, Errno::SRCH] {
        assert!(!pidfd_reports_exit(Err(error)));
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn exited_child_is_not_running_before_reaping() {
    use rustix::process::{Pid, PidfdFlags, WaitId, WaitIdOptions, pidfd_open, waitid};

    let mut child = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = Pid::from_child(&child);
    let pidfd_available = pidfd_open(pid, PidfdFlags::empty()).is_ok();
    assert!(pid_is_running(child.id(), "").unwrap());
    drop(child.stdin.take());
    waitid(
        WaitId::Pid(pid),
        WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
    )
    .unwrap();
    let running = pid_is_running(child.id(), "");
    assert!(child.wait().unwrap().success());
    // A host without pidfds retains the conservative positive kill -0 result.
    assert_eq!(running.unwrap(), !pidfd_available);
}

pub fn send_process_signal(pid: u32, signal: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        matches!(signal, "KILL" | "TERM"),
        "unsupported process signal: {signal}"
    );
    #[cfg(windows)]
    {
        let mut stopped = terminate_windows_tree(pid, signal == "KILL")?;
        if !stopped {
            stopped = terminate_windows_tree(pid, true)?;
        }
        if !stopped && windows_pid_is_running(pid, None)? {
            anyhow::bail!("failed to stop process {pid} with taskkill");
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let status = Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(pid.to_string())
            .status()?;
        // The process may exit between the caller's probe and this signal.
        anyhow::ensure!(
            status.success() || !pid_is_running(pid, "")?,
            "failed to send SIG{signal} to pid {pid}"
        );
        Ok(())
    }
}

pub fn force_kill_process_tree(pid: u32) -> std::io::Result<bool> {
    #[cfg(windows)]
    return terminate_windows_tree(pid, true);
    #[cfg(not(windows))]
    {
        Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
    }
}

pub async fn force_kill_process_tree_async(pid: u32) -> std::io::Result<bool> {
    #[cfg(windows)]
    {
        let mut command = tokio::process::Command::new("taskkill");
        command
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        prepare_background_tokio_command(&mut command);
        command.status().await.map(|status| status.success())
    }
    #[cfg(not(windows))]
    force_kill_process_tree(pid)
}

#[cfg(windows)]
fn terminate_windows_tree(pid: u32, force: bool) -> std::io::Result<bool> {
    let mut command = Command::new("taskkill");
    command
        .args(["/PID", &pid.to_string(), "/T"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if force {
        command.arg("/F");
    }
    prepare_background_command(&mut command);
    command.status().map(|status| status.success())
}

#[cfg(windows)]
fn windows_pid_is_running(pid: u32, expected_image_name: Option<&str>) -> std::io::Result<bool> {
    use winsafe::{HPROCESSLIST, co};

    let mut snapshot = HPROCESSLIST::CreateToolhelp32Snapshot(co::TH32CS::SNAPPROCESS, None)
        .map_err(|error| std::io::Error::from_raw_os_error(error.raw() as i32))?;
    for entry in snapshot.iter_processes() {
        let entry = entry.map_err(|error| std::io::Error::from_raw_os_error(error.raw() as i32))?;
        if entry.th32ProcessID == pid {
            return Ok(expected_image_name
                .is_none_or(|image_name| entry.szExeFile().eq_ignore_ascii_case(image_name)));
        }
    }
    Ok(false)
}

/// Start the child in its own process group so the whole tree can be killed
/// with [`kill_process_tree`]. Windows tracks the tree through taskkill.
pub fn isolate_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// Tokio counterpart of [`isolate_process_group`].
pub fn isolate_tokio_process_group(command: &mut tokio::process::Command) {
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(not(unix))]
    let _ = command;
}

/// Forcefully kill a child and every descendant it spawned. The child must
/// have been started with [`isolate_process_group`]. Returns whether the
/// tree kill was delivered; callers still reap the direct child.
pub fn kill_process_tree(pid: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let pid = i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        rustix::process::kill_process_group(pid, rustix::process::Signal::KILL)
            .map_err(std::io::Error::from)
    }
    #[cfg(windows)]
    {
        if terminate_windows_tree(pid, true)? {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "taskkill could not stop process tree {pid}"
            )))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// Async counterpart of [`kill_process_tree`].
pub async fn kill_process_tree_async(pid: u32) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if force_kill_process_tree_async(pid).await? {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "taskkill could not stop process tree {pid}"
            )))
        }
    }
    #[cfg(not(windows))]
    kill_process_tree(pid)
}

/// Image name of the running executable, used to guard PID reuse.
pub fn current_executable_image_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| super::files::executable_file_name("codex-mixin"))
}

/// Shutdown requests the process honours: Ctrl-C everywhere, plus SIGTERM
/// from service managers on Unix. Install before serving so a registration
/// failure surfaces immediately.
pub struct ShutdownSignal {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl ShutdownSignal {
    pub fn install() -> std::io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            terminate: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
        })
    }

    /// Resolve when a shutdown is requested.
    pub async fn recv(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = self.terminate.recv() => {}
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Kill a child started with [`isolate_tokio_process_group`] together with
/// every descendant, then reap it. Unix signals the whole process group even
/// after the leader exited, because descendants can outlive it. Windows only
/// walks the tree while the child still runs, so a reused PID is never hit.
pub async fn terminate_isolated_tokio_child(pid: Option<u32>, child: &mut tokio::process::Child) {
    if let Some(pid) = pid {
        #[cfg(unix)]
        let _ = kill_process_tree(pid);
        #[cfg(not(unix))]
        if child.try_wait().ok().flatten().is_none() {
            let _ = kill_process_tree_async(pid).await;
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// Blocking counterpart of [`terminate_isolated_tokio_child`] for a child
/// started with [`isolate_process_group`]. Falls back to killing the direct
/// child when the tree kill cannot be delivered; does not reap.
pub fn terminate_isolated_child(child: &mut std::process::Child) -> std::io::Result<()> {
    match kill_process_tree(child.id()) {
        Ok(()) => Ok(()),
        Err(_) if child.try_wait()?.is_some() => Ok(()),
        Err(error) => child.kill().map_err(|_| error),
    }
}

/// Windows PowerShell 5.1 by absolute path, so spawning never depends on the
/// child's `PATH` (tests and service hosts may clear it).
#[cfg(windows)]
pub fn system_powershell() -> anyhow::Result<std::path::PathBuf> {
    use anyhow::Context;
    let root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("windir"))
        .context("SystemRoot and windir are not set")?;
    let path =
        std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    anyhow::ensure!(path.is_file(), "PowerShell not found at {}", path.display());
    Ok(path)
}
