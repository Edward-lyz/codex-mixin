//! Locating and driving coding-agent CLIs on each OS: executable lookup with
//! native launcher names, real-path resolution, bounded command runs and the
//! cross-process update lock. Desktop registration lives in `agent_apps`.
//!
//! Functions here touch the file system and start processes; async callers
//! use `spawn_blocking`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::Context;
use wait_timeout::ChildExt;

/// Lines of command output kept in a failure message.
const FAILURE_TAIL_LINES: usize = 3;

/// Devin follows XDG on Unix and the native roaming configuration on Windows.
pub fn devin_settings_path() -> anyhow::Result<PathBuf> {
    let root = if cfg!(windows) {
        super::framework_app_root()?.join("devin")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| super::home_dir().join(".config"))
            .join("devin")
    };
    anyhow::ensure!(
        root.is_absolute(),
        "Devin configuration root must be absolute"
    );
    Ok(root.join("config.json"))
}

/// Zed uses ~/.config on macOS rather than Application Support.
pub fn zed_settings_path() -> anyhow::Result<PathBuf> {
    let root = if cfg!(windows) {
        super::framework_app_root()?
    } else if cfg!(target_os = "macos") {
        super::home_dir_required()?.join(".config")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or(super::home_dir_required()?.join(".config"))
    };
    anyhow::ensure!(
        root.is_absolute(),
        "Zed configuration root must be absolute"
    );
    Ok(root.join("zed/settings.json"))
}

/// A bounded Aside runtime call. The marker carries only a model selection;
/// credentials stay in Aside's private provider file.
pub fn aside_default_model(
    account: &str,
    selection: Option<&serde_json::Value>,
) -> anyhow::Result<serde_json::Value> {
    anyhow::ensure!(
        account.starts_with('u')
            && account.len() > 1
            && account[1..].bytes().all(|byte| byte.is_ascii_digit()),
        "invalid Aside account"
    );
    let program = find_command("aside").context("Aside executable is not installed")?;
    let mut command = super::launcher_command(&program);
    let mut expression = String::new();
    if let Some(selection) = selection {
        expression.push_str(&format!(
            "aside.settings.set('defaultModel',{});",
            serde_json::to_string(selection)?
        ));
    }
    expression.push_str("console.log('CODEX_MIXIN_ASIDE_STATE '+JSON.stringify(aside.settings.get('defaultModel')??null))");
    command.args(["repl", "--account", account, "--host", "local", &expression]);
    let outcome = run_command(command, Duration::from_secs(3), "Aside runtime").map_err(|_| {
        anyhow::anyhow!("Aside runtime is unavailable; configuration remains staged")
    })?;
    let line = outcome
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("CODEX_MIXIN_ASIDE_STATE "))
        .context("Aside returned no confirmed model selection")?;
    let actual: serde_json::Value =
        serde_json::from_str(line).context("invalid Aside model selection")?;
    if let Some(selection) = selection {
        anyhow::ensure!(
            actual == *selection,
            "Aside did not confirm the requested model selection"
        );
    }
    Ok(actual)
}

/// Open a private handoff page instead of putting the key-bearing Cindy URI
/// on a command line. Cindy performs its own final import confirmation.
pub fn open_cindy_import(page: &Path, uri: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        page.is_absolute()
            && uri.starts_with("cindy://provider/import?v=1&data=")
            && uri
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b":/?=&_-".contains(&byte)),
        "invalid Cindy import handoff"
    );
    super::ensure_owner_only_dir(page.parent().context("Cindy handoff has no parent")?)?;
    let html = format!(
        "<!doctype html><meta charset=utf-8><title>Codex Mixin import</title><p>Import the gateway provider, then confirm in Cindy.</p><a href=\"{}\">Continue in Cindy</a>",
        uri.replace('&', "&amp;")
    );
    super::write_owner_only(page, html.as_bytes())?;
    let mut command = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        let mut command = Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        Command::new("xdg-open")
    };
    command.arg(page);
    run_command(command, Duration::from_secs(10), "Cindy import handoff")?;
    Ok(())
}

pub use super::agent_apps::DesktopApp;
pub use super::agent_apps::desktop_app_installation;

/// What a finished command printed.
#[derive(Debug)]
pub struct CommandOutcome {
    /// Standard output alone, for callers that parse it as data.
    pub stdout: String,
    /// Standard output and standard error, without ANSI colour, for version
    /// probes and failure messages.
    pub text: String,
}

/// Where a command name is on `PATH`, native launcher names included. Desktop
/// apps inherit a smaller PATH than terminal sessions, so also check the
/// platform's standard user/system CLI installation directories afterwards.
/// A known launcher belonging to a different editor is skipped in place.
pub fn find_command(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains(['/', '\\']) || name == "." || name == ".." {
        return None;
    }
    let mut directories: Vec<_> = std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .collect();
    if let Ok(home) = super::home_dir_required() {
        directories.extend([
            home.join(".local/bin"),
            home.join(".cargo/bin"),
            home.join(".bun/bin"),
        ]);
    }
    #[cfg(windows)]
    for variable in ["APPDATA", "LOCALAPPDATA"] {
        if let Some(root) = std::env::var_os(variable).filter(|value| !value.is_empty()) {
            let root = PathBuf::from(root);
            directories.extend([root.join("npm"), root.join("Microsoft/WinGet/Links")]);
        }
    }
    #[cfg(target_os = "macos")]
    directories.extend([
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ]);
    #[cfg(target_os = "linux")]
    directories.extend([
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/snap/bin"),
    ]);
    for directory in directories {
        // A current-directory PATH entry must not make an untrusted project
        // binary eligible for background version/upgrade probes.
        if !directory.is_absolute() {
            continue;
        }
        for candidate in super::path_executable_candidates(&directory, name) {
            if is_executable_file(&candidate) && matches_editor_launcher(name, &candidate) {
                return Some(candidate);
            }
        }
    }
    if name == "pi" {
        return pi_installer_launcher();
    }
    None
}

/// The installer only links Pi onto PATH when a suitable directory exists.
/// Its private copies of other tools must never take part in normal lookup.
fn pi_installer_launcher() -> Option<PathBuf> {
    let agent = match std::env::var_os("PI_CODING_AGENT_DIR").filter(|value| !value.is_empty()) {
        Some(value) => {
            let path = PathBuf::from(value);
            if let Ok(relative) = path.strip_prefix("~") {
                super::home_dir_required().ok()?.join(relative)
            } else {
                path
            }
        }
        None => super::home_dir_required().ok()?.join(".pi/agent"),
    };
    if !agent.is_absolute() || !agent.join("install/managed-install.json").is_file() {
        return None;
    }
    let bin = agent.join("bin");
    let launcher = bin.join(if cfg!(windows) { "pi.cmd" } else { "pi" });
    // The public link may be a symlink, the private launcher is a script.
    (!bin.is_symlink() && !launcher.is_symlink() && is_executable_file(&launcher))
        .then_some(launcher)
}

/// Several editors ship an executable named "code". VS Code also puts its
/// own Copilot installer shim on PATH, even without a standalone Copilot CLI.
fn matches_editor_launcher(name: &str, candidate: &Path) -> bool {
    if !matches!(name, "code" | "code-insiders" | "codium" | "copilot") {
        return true;
    }
    let Some(product) = editor_identity(&real_executable(candidate)) else {
        // Keep ordinary user wrappers and installations without metadata.
        return true;
    };
    // A bundled Copilot launcher never identifies an independent CLI.
    matches!(
        (name, product.as_str()),
        (
            "code",
            "code" | "code-oss" | "code - oss" | "visual studio code"
        ) | (
            "code-insiders",
            "code-insiders" | "code - insiders" | "visual studio code - insiders"
        ) | ("codium", "codium" | "vscodium")
    )
}

/// Only consult the product in a known editor layout. A manifest higher up
/// in a checkout or the user's home says nothing about a local executable.
fn editor_identity(executable: &Path) -> Option<String> {
    const PRODUCT: &str = "resources/app/product.json";
    let mut bin = executable.parent()?;
    let copilot_shim = bin.file_name()?.eq_ignore_ascii_case("copilot-shim");
    if copilot_shim {
        bin = bin.parent()?;
    }
    if !bin.file_name()?.eq_ignore_ascii_case("bin") {
        return None;
    }
    let root = bin.parent()?;
    if root.ends_with("Resources/app") || root.ends_with("resources/app") {
        return editor_product(&root.join("product.json"));
    }
    let product = editor_product(&root.join(PRODUCT));
    if product.is_some() || !copilot_shim {
        return product;
    }
    // VS Code's Windows updater places the payload beside bin in a
    // directory named by the first ten lowercase hex digits of a build.
    // Inspect only this level and never follow a sibling directory link.
    std::fs::read_dir(root).ok()?.find_map(|entry| {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_str()?;
        if name.len() != 10
            || !name
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || !entry.file_type().ok()?.is_dir()
        {
            return None;
        }
        editor_product(&entry.path().join(PRODUCT))
    })
}

fn editor_product(path: &Path) -> Option<String> {
    const PRODUCT_LIMIT: u64 = 4 * 1024 * 1024;
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Product {
        application_name: Option<String>,
        name_short: Option<String>,
    }
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > PRODUCT_LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(PRODUCT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > PRODUCT_LIMIT {
        return None;
    }
    let product: Product = serde_json::from_slice(&bytes).ok()?;
    [
        product.application_name.as_deref(),
        product.name_short.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|value| !value.is_empty())
    .map(str::to_ascii_lowercase)
}

/// The file a launcher really runs, with symbolic links and Windows
/// junctions resolved; the input path when it cannot be resolved.
pub fn real_executable(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim_prefix(resolved)
}

#[cfg(windows)]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    // canonicalize answers with a \\?\ verbatim path on Windows; pattern
    // matching and display want the plain form back.
    let text = path.to_string_lossy();
    if let Some(plain) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(plain);
    }
    path
}

#[cfg(not(windows))]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// True when the old Cursor CLI launcher now runs Grok Build's agent host.
pub fn cursor_runs_grok(path: &Path) -> bool {
    let real = real_executable(path);
    if real
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            name == "agent-host" || name == "agent-host.exe" || name.starts_with("agent-host-")
        })
    {
        return true;
    }
    // Windows's channel switch installs a .cmd shim rather than a symlink.
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd"))
        && std::fs::File::open(path).ok().is_some_and(|file| {
            use std::io::Read;
            let mut data = Vec::new();
            file.take(8192).read_to_end(&mut data).is_ok()
                && String::from_utf8_lossy(&data)
                    .to_ascii_lowercase()
                    .contains("agent-host.exe")
        })
}

/// Find an official installer, a migrated Cursor launcher, or the Homebrew cask.
pub fn grok_build_cli_program() -> Option<PathBuf> {
    let home = super::grok_home();
    [
        super::executable_file_name("grok"),
        super::executable_file_name("agent-host"),
    ]
    .into_iter()
    .map(|name| home.join("bin").join(name))
    .find(|path| path.is_file())
    .or_else(|| find_command("cursor-agent").filter(|path| cursor_runs_grok(path)))
    .or_else(|| {
        find_command("grok").filter(|path| {
            let real = real_executable(path);
            real.starts_with(&home)
                || real
                    .components()
                    .any(|part| part.as_os_str() == "grok-build")
                || cursor_runs_grok(path)
        })
    })
}

fn private_inference_product(path: &Path, rebranded_install: bool) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|product| product["nameShort"].as_str().map(str::to_owned))
        .is_some_and(|name| {
            name.trim().eq_ignore_ascii_case("Grok Build Private Inference")
                // Current Windows releases still use this metadata under the
                // rebranded install name (yetone/magpie#9776).
                || (rebranded_install && name.trim().eq_ignore_ascii_case("Cursor Private Inference"))
        })
}

/// Apply the same file and Unix execute-bit checks to a resolved release
/// entry as to a PATH candidate. Missing or inaccessible files fail closed.
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Find only the current desktop edition that accepts private-inference credentials.
pub fn cursor_editor_program() -> anyhow::Result<PathBuf> {
    let mut candidates = Vec::new();
    if cfg!(target_os = "macos") {
        for root in [
            PathBuf::from("/Applications"),
            super::home_dir_required()?.join("Applications"),
        ] {
            for app in [
                "Grok Build Private Inference.app",
                "Grok Build.app",
                "Cursor.app",
            ] {
                let bundle = root.join(app).join("Contents");
                let product = bundle.join("Resources/app/product.json");
                for name in [
                    "Grok Build Private Inference",
                    "Grok Build",
                    "Cursor",
                    "Electron",
                ] {
                    candidates.push((
                        bundle.join("MacOS").join(name),
                        product.clone(),
                        app == "Grok Build Private Inference.app",
                    ));
                }
            }
        }
    } else if cfg!(windows) {
        for variable in ["LOCALAPPDATA", "ProgramFiles"] {
            if let Some(root) = std::env::var_os(variable) {
                let root = PathBuf::from(root);
                for base in [root.join("Programs"), root] {
                    for dir in ["Grok Build Private Inference", "Grok Build", "cursor"] {
                        let install = base.join(dir);
                        let product = install.join("resources/app/product.json");
                        for name in [
                            "Grok Build Private Inference.exe",
                            "Grok Build.exe",
                            "Cursor.exe",
                        ] {
                            candidates.push((
                                install.join(name),
                                product.clone(),
                                dir == "Grok Build Private Inference",
                            ));
                        }
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    if let Ok(Some((exe, _))) = desktop_app_installation(DesktopApp::GrokBuildPrivateInference)
        && let Some(dir) = exe.parent()
    {
        candidates.push((exe.clone(), dir.join("resources/app/product.json"), true));
    }
    for command in ["grok-build-private-inference", "cursor"] {
        if let Some(program) = find_command(command) {
            let app = real_executable(&program);
            if let Some(dir) = app.parent() {
                candidates.push((app.clone(), dir.join("resources/app/product.json"), false));
            }
        }
    }
    let found = candidates
        .into_iter()
        .find(|(exe, product, rebranded_install)| {
            is_executable_file(exe) && private_inference_product(product, *rebranded_install)
        })
        .map(|(exe, _, _)| exe);
    found.ok_or_else(|| {
        anyhow::anyhow!("Grok Build Private Inference desktop executable is not installed")
    })
}

/// Run a prepared command to completion within `timeout`. The command never
/// reads standard input. A failure keeps the exit status and the last output
/// lines; a timeout kills the child and reports itself.
pub fn run_command(
    command: Command,
    timeout: Duration,
    what: &str,
) -> anyhow::Result<CommandOutcome> {
    run_command_with_input(command, timeout, what, None)
}

/// Supply private native-tool input through a pipe, never through argv.
/// Errors deliberately omit tool output when input may contain credentials.
pub fn run_command_with_input(
    mut command: Command,
    timeout: Duration,
    what: &str,
    input: Option<Vec<u8>>,
) -> anyhow::Result<CommandOutcome> {
    let private_input = input.is_some();
    anyhow::ensure!(
        input.as_ref().is_none_or(|bytes| bytes.len() <= 64 * 1024),
        "native tool input is too large"
    );
    command
        .stdin(if private_input {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().with_context(|| format!("run {what}"))?;
    if let Some(input) = input {
        let pipe = child.stdin.take();
        std::thread::spawn(move || {
            if let Some(mut pipe) = pipe {
                let _ = std::io::Write::write_all(&mut pipe, &input);
            }
        });
    }
    // Read both pipes while the child runs: a child that prints more than a
    // pipe buffer would otherwise block until the timeout fires.
    let stdout_reader = std::thread::spawn({
        let pipe = child.stdout.take();
        move || read_pipe(pipe)
    });
    let stderr_reader = std::thread::spawn({
        let pipe = child.stderr.take();
        move || read_pipe(pipe)
    });
    let status = match child
        .wait_timeout(timeout)
        .with_context(|| format!("wait for {what}"))?
    {
        Some(status) => status,
        None => {
            // A child that leads its own process group (see
            // `isolate_process_group`) is ended together with everything it
            // started, such as the profile hooks of a login shell; any other
            // child is killed alone. Do not join the readers here: a
            // descendant that outlives the killed child can hold the pipes
            // open, and the timeout must still return. The readers end when
            // the pipes close.
            let _ = super::process::terminate_isolated_child(&mut child);
            let _ = child.wait();
            anyhow::bail!("{what} timed out after {}s", timeout.as_secs());
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    let mut combined = stdout.clone();
    if !stderr.trim().is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    let text = strip_ansi(&combined);
    if !status.success() {
        if private_input {
            anyhow::bail!("{what} failed with {status}");
        }
        let tail = last_lines(&text, FAILURE_TAIL_LINES);
        return Err(if tail.is_empty() {
            anyhow::anyhow!("{what} failed with {status}")
        } else {
            anyhow::anyhow!("{what} failed with {status}: {tail}")
        });
    }
    Ok(CommandOutcome { stdout, text })
}

/// What `<program> --version` printed, for callers that parse a version out
/// of it.
pub fn probe_version_output(program: &Path, timeout: Duration) -> anyhow::Result<String> {
    let mut command = super::launcher_command(program);
    // Some Cline releases start a detached npm update even for --version.
    // Keep the opt-out local to the probe, including script launchers.
    if program
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cline"))
    {
        command.env("CLINE_NO_AUTO_UPDATE", "1");
    }
    command.arg("--version");
    Ok(run_command(
        command,
        timeout,
        &format!("{} --version", program.display()),
    )?
    .text)
}

fn read_pipe(pipe: Option<impl Read>) -> String {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(length) => {
                    let keep = length.min((1usize << 20).saturating_sub(bytes.len()));
                    bytes.extend_from_slice(&chunk[..keep]);
                }
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The last `count` non-empty lines of `text`, without colour, joined by
/// ` · `.
fn last_lines(text: &str, count: usize) -> String {
    let plain = strip_ansi(text);
    let mut kept: Vec<&str> = Vec::new();
    for line in plain.lines().rev() {
        if kept.len() == count {
            break;
        }
        let line = line.trim();
        if !line.is_empty() {
            kept.push(line);
        }
    }
    kept.reverse();
    kept.join(" · ")
}

/// Drop ANSI escape sequences so error text stays readable in the UI.
fn strip_ansi(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character != '\u{1b}' {
            output.push(character);
            continue;
        }
        // CSI: ESC [ … one final byte in @..~
        if characters.next() == Some('[') {
            for next in characters.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        }
    }
    output
}

/// A global npm install: the prefix npm installed into and the npm launcher
/// that owns it.
#[derive(Clone, Debug)]
pub struct NpmGlobalInstall {
    pub prefix: PathBuf,
    pub npm: PathBuf,
}

/// The npm launcher and prefix of a global `node_modules` directory, when
/// the directory is one: `<prefix>/lib/node_modules` on Unix,
/// `<prefix>/node_modules` on Windows. The launcher is the npm inside the
/// prefix when present, so an update cannot land in another npm's tree.
pub fn npm_global_install(modules: &Path) -> Option<NpmGlobalInstall> {
    let parent = modules.parent()?;
    let prefix = if cfg!(windows) {
        parent.to_path_buf()
    } else {
        // …/lib/node_modules, where … is the prefix
        if parent.file_name()?.to_str()? != "lib" {
            return None;
        }
        parent.parent()?.to_path_buf()
    };
    let local_npm = if cfg!(windows) {
        prefix.join("npm.cmd")
    } else {
        prefix.join("bin").join("npm")
    };
    let npm = if local_npm.is_file() {
        local_npm
    } else {
        find_command("npm")?
    };
    Some(NpmGlobalInstall { prefix, npm })
}

/// Whether this user can create files in `directory` right now, probed with
/// a temporary file so read-only mounts and Windows ACLs are both covered.
pub fn directory_writable(directory: &Path) -> bool {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".codex-mixin-write-test");
    match builder.tempfile_in(directory) {
        Ok(file) => {
            drop(file);
            true
        }
        Err(_) => false,
    }
}

/// Whether `real` is the CLI launcher a vendor installer put directly in
/// `~/.local/bin` (Windows keeps `claude.exe` there instead of a link into a
/// versioned folder).
pub fn is_local_bin_launcher(real: &Path, stem: &str) -> bool {
    let Ok(home) = super::home_dir_required() else {
        return false;
    };
    let directory = home.join(".local").join("bin");
    let Some(parent) = real.parent() else {
        return false;
    };
    if !same_path_text(parent, &directory) {
        return false;
    }
    real.file_name().and_then(|name| name.to_str())
        == Some(super::executable_file_name(stem).as_str())
}

fn same_path_text(left: &Path, right: &Path) -> bool {
    let left = left.to_string_lossy();
    let right = right.to_string_lossy();
    if cfg!(windows) {
        left.eq_ignore_ascii_case(&right)
    } else {
        left == right
    }
}

/// Cross-process lock held while one agent's CLI is updated, so the CLI and
/// the menu app never upgrade the same agent at once.
pub struct AgentUpdateLock {
    file: std::fs::File,
}

impl AgentUpdateLock {
    /// Take the lock for `agent_id` under the user's state directory, or
    /// `None` while another process holds it.
    pub fn try_acquire(agent_id: &str) -> anyhow::Result<Option<Self>> {
        // Agent binaries and their updater working directory belong to the
        // OS user, not a particular Mixin configuration or portable volume.
        let directory = super::home_dir_required()?
            .join(".codex-mixin")
            .join("agent-updates");
        Self::try_acquire_in(&directory, agent_id)
    }

    fn try_acquire_in(directory: &Path, agent_id: &str) -> anyhow::Result<Option<Self>> {
        anyhow::ensure!(
            !agent_id.is_empty()
                && agent_id
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric()
                        || character == '-'
                        || character == '_'),
            "invalid agent id for the update lock: {agent_id}"
        );
        std::fs::create_dir_all(directory)
            .with_context(|| format!("create {}", directory.display()))?;
        let path = directory.join(format!("{agent_id}.lock"));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(Some(Self { file })),
            // Windows reports contention as ERROR_LOCK_VIOLATION, not WouldBlock.
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                Ok(None)
            }
            Err(error) => Err(error).with_context(|| format!("lock {}", path.display())),
        }
    }
}

impl Drop for AgentUpdateLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}
