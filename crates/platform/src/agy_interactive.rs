//! Native PTY transport for the unmodified official AGY executable running
//! its terminal UI. Blocking terminal I/O stays on owned threads; dropping
//! the handle ends them.
//!
//! Caller: the runtime's AGY sessions. Owner: the returned handle; dropping
//! it kills the process. Platforms: unix PTYs through portable-pty; other
//! platforms fail at spawn. Failure: a Failed event carries the reason and a
//! spawn error is returned directly.
use std::io::{Read, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tokio::sync::mpsc;

use super::claude_interactive::InteractiveChild;

/// One message for the terminal UI's prompt. The transport pastes it as a
/// bracketed paste and submits it with Enter.
pub type TuiInput = mpsc::Sender<String>;

/// What the terminal UI did besides rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiEvent {
    /// The prompt is shown and accepts a message.
    Ready,
    /// The UI asked the user something and received the fixed answer.
    Answered(&'static str),
    /// The UI cannot continue: the message names the reason.
    Failed(String),
}

/// Footer of the main screen; it is present only while the prompt accepts input.
const FOOTER: &str = "? for shortcuts";
const COLOR_SCHEME: &str = "Choose your color scheme";
const TERMS: &str = "Terms of Service";
const TRUST: &str = "Do you trust the contents of this project?";
/// The welcome banner always says "not signed in" even for signed-in
/// accounts; the login picker is the actual signed-out screen.
const LOGIN_PICKER: &str = "Select login method:";
const PERMISSION: &str = "Allow calling this tool?";
const INTERRUPTED: &str = "What should Antigravity CLI do instead?";
/// Reply that keeps an interrupted turn going without user input.
const CONTINUE: &str = "Continue without that step and give your final answer.";
/// Interrupted turns a single process may recover from.
const MAX_INTERRUPTS: usize = 3;
/// The first-run pages must be answered before this; the session manager
/// waits a little longer for the resulting event.
const READY_TIMEOUT: Duration = Duration::from_secs(45);
/// PTY size: a common 140x45 terminal bucket, stable for the account.
const ROWS: u16 = 45;
const COLS: u16 = 140;
/// Re-answer a dialog only after the terminal had time to redraw.
const DIALOG_COOLDOWN: Duration = Duration::from_secs(1);
/// Terminal poll cadence, matching the session store poll interval.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Start the terminal UI. The command must describe an interactive run; a
/// resume target is appended as the CLI's own resume flag. Onboarding pages
/// are answered with their default choice, permission dialogs are allowed
/// once, and interrupted turns receive a fixed continuation.
pub fn spawn_tui(
    command: &std::process::Command,
    resume: Option<&str>,
) -> anyhow::Result<(InteractiveChild, TuiInput, mpsc::Receiver<TuiEvent>)> {
    let mut argv: Vec<std::ffi::OsString> = std::iter::once(command.get_program().to_owned())
        .chain(command.get_args().map(ToOwned::to_owned))
        .collect();
    if let Some(resume) = resume {
        argv.extend([
            std::ffi::OsString::from("--resume"),
            std::ffi::OsString::from(resume),
        ]);
    }
    let mut builder = CommandBuilder::from_argv(argv);
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => builder.env(name, value),
            None => builder.env_remove(name),
        }
    }
    // Keep a real terminal's TERM when the gateway was started from one.
    let command_term = command
        .get_envs()
        .any(|(name, value)| name == "TERM" && value.is_some());
    if !command_term && std::env::var_os("TERM").is_none() {
        builder.env("TERM", "xterm-256color");
    }
    if let Some(cwd) = command.get_current_dir() {
        builder.cwd(cwd);
    }
    let pair = native_pty_system().openpty(PtySize {
        rows: ROWS,
        cols: COLS,
        pixel_width: 0,
        pixel_height: 0,
    })?;
    let mut child = pair
        .slave
        .spawn_command(builder)
        .context("start interactive AGY PTY")?;
    let killer = child.clone_killer();
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader()?;
    let writer = Arc::new(Mutex::new(pair.master.take_writer()?));
    let screen = Arc::new(Mutex::new(vt100::Parser::new(ROWS, COLS, 0)));
    let terminal = screen.clone();
    let reply_writer = writer.clone();
    std::thread::spawn(move || {
        let mut bytes = [0; 8192];
        while let Ok(size) = reader.read(&mut bytes) {
            if size == 0 {
                break;
            }
            if let Ok(mut parser) = terminal.lock() {
                parser.process(&bytes[..size]);
            }
            // Device queries block the first render until answered.
            let mut reply: Option<&[u8]> = None;
            if bytes[..size].windows(4).any(|part| part == b"\x1b[6n") {
                reply = Some(b"\x1b[1;1R");
            } else if device_query(&bytes[..size]) {
                reply = Some(b"\x1b[?1;2c");
            }
            if let Some(reply) = reply
                && let Ok(mut output) = reply_writer.lock()
            {
                let _ = output.write_all(reply);
                let _ = output.flush();
            }
        }
    });
    let stopped = Arc::new(AtomicBool::new(false));
    let stop = stopped.clone();
    let (input, mut incoming) = mpsc::channel::<String>(4);
    let (sender, events) = mpsc::channel(16);
    let driver = std::thread::spawn(move || {
        // The master end must outlive the reader thread.
        let _master = pair.master;
        let result = drive(&mut child, &screen, &writer, &stop, &sender, &mut incoming);
        let _ = child.kill();
        let _ = child.wait();
        if let Err(error) = result {
            let _ = sender.try_send(TuiEvent::Failed(error.to_string()));
        }
    });
    Ok((
        InteractiveChild {
            stopped,
            killer,
            driver: Some(driver),
        },
        input,
        events,
    ))
}

/// Whether a chunk carries a device-attributes query (CSI ... c).
fn device_query(bytes: &[u8]) -> bool {
    bytes.windows(2).enumerate().any(|(start, part)| {
        if part != b"\x1b[" {
            return false;
        }
        let mut rest = &bytes[start + 2..];
        rest = &rest[..rest.len().min(8)];
        let params = rest
            .iter()
            .take_while(|byte| matches!(byte, b'0'..=b'9' | b';' | b'?'))
            .count();
        params < rest.len() && rest[params] == b'c'
    })
}

fn drive(
    child: &mut Box<dyn portable_pty::Child + Send + Sync>,
    screen: &Arc<Mutex<vt100::Parser>>,
    writer: &Arc<Mutex<Box<dyn Write + Send>>>,
    stop: &AtomicBool,
    sender: &mpsc::Sender<TuiEvent>,
    incoming: &mut mpsc::Receiver<String>,
) -> anyhow::Result<()> {
    let mut ready = false;
    let mut answered = [false; 3];
    let mut last_answer: Option<Instant> = None;
    let mut interrupts = 0usize;
    let start = Instant::now();
    loop {
        if stop.load(Ordering::Acquire) || sender.is_closed() {
            return Ok(());
        }
        if child.try_wait()?.is_some() {
            bail!("interactive AGY exited before the turn finished");
        }
        let display = screen
            .lock()
            .map(|parser| parser.screen().contents())
            .unwrap_or_default();
        if display.contains(LOGIN_PICKER) {
            bail!("interactive AGY is not signed in");
        }
        anyhow::ensure!(
            ready || start.elapsed() < READY_TIMEOUT,
            "interactive AGY did not reach its prompt within 45s"
        );
        let dialog = display.contains(PERMISSION) || display.contains(INTERRUPTED);
        let pages = [COLOR_SCHEME, TERMS, TRUST];
        for (index, page) in pages.iter().enumerate() {
            if !answered[index] && display.contains(page) {
                // Defaults: first scheme, agree and finish, trust this folder.
                write(writer, if index == 1 { b"\x1b[B\x1b[C\r" } else { b"\r" })?;
                answered[index] = true;
                last_answer = Some(Instant::now());
            }
        }
        if dialog && last_answer.is_none_or(|at| at.elapsed() > DIALOG_COOLDOWN) {
            if display.contains(INTERRUPTED) {
                anyhow::ensure!(
                    interrupts < MAX_INTERRUPTS,
                    "interactive AGY interrupted the turn {MAX_INTERRUPTS} times"
                );
                paste(writer, CONTINUE)?;
                interrupts += 1;
                let _ = sender.try_send(TuiEvent::Answered("interrupted"));
            } else {
                // Allow this call once; the profile pre-authorizes the
                // bridge, so anything else is unexpected and still bounded.
                write(writer, b"\r")?;
                let _ = sender.try_send(TuiEvent::Answered("permission"));
            }
            last_answer = Some(Instant::now());
        }
        let idle_now = !dialog && display.contains(FOOTER);
        if idle_now && !ready {
            ready = true;
            if sender.try_send(TuiEvent::Ready).is_err() {
                return Ok(());
            }
        }
        if ready
            && idle_now
            && let Ok(text) = incoming.try_recv()
        {
            paste(writer, &text)?;
            write(writer, b"\r")?;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn write(writer: &Arc<Mutex<Box<dyn Write + Send>>>, bytes: &[u8]) -> anyhow::Result<()> {
    let mut output = writer
        .lock()
        .map_err(|_| anyhow::anyhow!("terminal writer poisoned"))?;
    output.write_all(bytes)?;
    output.flush()?;
    Ok(())
}

/// Bracketed paste keeps newlines and leading slashes from becoming keys.
fn paste(writer: &Arc<Mutex<Box<dyn Write + Send>>>, text: &str) -> anyhow::Result<()> {
    let mut safe = String::with_capacity(text.len());
    // A leading slash is a command; name the text so it stays a message.
    if text.trim_start().starts_with('/') {
        safe.push_str("User message:\n");
    }
    for character in text.chars() {
        if character.is_control() && !matches!(character, '\n' | '\r' | '\t') {
            safe.push_str(&format!("\\u{:04x}", character as u32));
        } else {
            safe.push(character);
        }
    }
    let safe = safe.as_str();
    let mut output = writer
        .lock()
        .map_err(|_| anyhow::anyhow!("terminal writer poisoned"))?;
    output.write_all(b"\x1b[200~")?;
    output.write_all(safe.as_bytes())?;
    output.write_all(b"\x1b[201~")?;
    output.flush()?;
    Ok(())
}
