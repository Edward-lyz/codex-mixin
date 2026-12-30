#![forbid(unsafe_code)]

use std::io::IsTerminal;

mod cli;
#[path = "../panel/mod.rs"]
mod panel;

pub(crate) use cli::commands::service::listener;

fn main() -> anyhow::Result<()> {
    if codex_mixin::platform::run_startup_service_operation_if_requested()? {
        return Ok(());
    }
    if let Some(code) = codex_mixin::handle_claude_code_browser_intercept() {
        std::process::exit(code);
    }
    let runtime = build_runtime(runs_long_running_server())?;
    runtime.block_on(run());
    Ok(())
}

/// A single user proxy does not need one worker per CPU core, and a one-shot
/// CLI invocation (`status --json` is polled by the desktop app) should not
/// start a worker pool it will immediately exit.
fn build_runtime(long_running: bool) -> anyhow::Result<tokio::runtime::Runtime> {
    if long_running {
        let worker_threads =
            std::thread::available_parallelism().map_or(2, |threads| threads.get().clamp(2, 4));
        Ok(tokio::runtime::Builder::new_multi_thread()
            .worker_threads(worker_threads)
            .max_blocking_threads(8)
            .thread_keep_alive(std::time::Duration::from_secs(15))
            .enable_all()
            .build()?)
    } else {
        Ok(tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?)
    }
}

/// Whether this invocation owns a process that keeps serving past startup.
///
/// Mirrors what `cli::entrypoint` dispatches: the gateway (`start`, `serve`),
/// the control panel (`panel`), the benchmark proxy, a foreground
/// `service start`, or the interactive panel opened with no subcommand.
fn runs_long_running_server() -> bool {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let no_tui = std::env::args_os().any(|arg| arg == "--no-tui");
    let mut subcommand: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    for arg in std::env::args_os().skip(1) {
        let arg = arg.to_string_lossy();
        if subcommand.is_none() {
            if arg == "--no-tui" || arg == "--json-errors" {
                continue;
            }
            if arg.starts_with('-') {
                if matches!(arg.as_ref(), "-h" | "--help" | "-V" | "--version") {
                    return false;
                }
                continue;
            }
            subcommand = Some(arg.into_owned());
        } else {
            rest.push(arg.into_owned());
        }
    }
    let Some(subcommand) = subcommand else {
        // No subcommand opens the interactive control panel.
        return true;
    };
    match subcommand.as_str() {
        // `start --daemon` is a short-lived supervisor that spawns the real
        // gateway as a separate `start --log-file ...` process.
        "start" => !rest.iter().any(|arg| arg == "--daemon"),
        "serve" | "panel" | "benchmark" => true,
        // A TTY `setup` without `--no-tui` opens the interactive panel.
        "setup" => interactive && !no_tui,
        // Only the foreground service start owns the gateway process.
        "service" => {
            let service_command = rest.iter().find(|arg| !arg.starts_with('-'));
            service_command.is_some_and(|arg| arg == "start")
                && rest.iter().any(|arg| arg == "--foreground")
        }
        _ => false,
    }
}

async fn run() {
    cli::entrypoint(|start, installed_cli_path| {
        let (start_page, bind, json) = match start {
            cli::InteractiveStart::Dashboard { bind, json } => {
                (panel::StartPage::Dashboard, bind, json)
            }
            cli::InteractiveStart::Setup => (panel::StartPage::Setup, None, false),
        };
        Box::pin(panel::run(start_page, bind, installed_cli_path, json))
    })
    .await;
}
