use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::Context;
use clap::Parser;
use codex_mixin::application::provider::build::{AddProviderInput, UpdateProviderInput};
use codex_mixin::catalog::{
    apply_auto_review_override, codex_catalog_from_models_with_metadata, load_template_catalog,
};
use codex_mixin::config::GatewayConfig;
use codex_mixin::error::{ErrorReason, TLS_TRUST_HINT, tls_trust_failure};
use codex_mixin::server::AppState;
use console::style;
use indicatif::{ProgressBar, ProgressStyle};

use codex_mixin::ducx_auth_carrier::{DucxAuthCarrier, PREFIX, VERSION};

// One-decimal rounding promotes at scale - scale / 20_000.
const COUNT_UNITS: [(u64, &str); 6] = [
    (1_000_000_000_000_000_000, "E"),
    (1_000_000_000_000_000, "P"),
    (1_000_000_000_000, "T"),
    (1_000_000_000, "B"),
    (1_000_000, "M"),
    (1_000, "K"),
];

pub(crate) mod commands;
mod interface;
mod metadata;
mod proxy_trust;
mod runtime;

use commands::{
    benchmark_proxy, connect, context, doctor, maintenance, plugin, providers, report_hook,
    service, settings, status, update,
};
use connect::{agents, claude, claude_desktop, codex, dsh, managed_auth, opencode, pi};
use managed_auth::setup as ducx_setup;
use providers::setup;
use settings::{
    apply as config_apply, cors, ech, fusion as fusion_config, keys, route as route_config,
};

use benchmark_proxy::{benchmark_start, benchmark_status};
use claude::{
    claude_status, install_claude, sync_installed_claude_client_key, sync_installed_claude_models,
    uninstall_claude,
};
use codex::{
    InstallCodexOptions, install_codex, refresh_default_managed_codex_catalog,
    sync_installed_codex_client_key, uninstall_codex,
};
use doctor::doctor;
use dsh::{install_dsh, sync_installed_dsh_client_key, sync_installed_dsh_models, uninstall_dsh};
use ducx_setup::ensure_managed_ducx;
use fusion_config::{delete_fusion_profile, get_fusion_profile, set_fusion_profile};
use maintenance::migrate_history;
use metadata::{load_model_metadata_resolver, refresh_metadata};
use opencode::{
    install_opencode, sync_installed_opencode_client_key, sync_installed_opencode_models,
    uninstall_opencode,
};
use pi::{install_pi, sync_installed_pi_client_key, sync_installed_pi_models, uninstall_pi};
use providers::{
    add_provider, discover_models, list_providers, probe_selected_models, reauthorize_provider,
    remove_provider, reorder_providers, select_models, set_provider_enabled, test_provider,
    update_provider,
};
use service::{init_tracing, logs, restart, start, stop};
use status::{
    export_config, import_config, models, probe_web_search, quota, show_config, status, usage,
    usage_daily, usage_offline_turns, usage_series, usage_turns,
};

/// The file this command writes its own log to, if any.
///
/// Reporting commands log to their own reporting file rather than the
/// gateway's. Only choosing the sink happens here: publishing a path as the
/// gateway's log location belongs to the start flow, once the gateway
/// actually holds its running identity, so neither a report command nor a
/// rejected start can repoint `service logs` and `doctor`.
fn command_log(command: &Option<Command>) -> Option<PathBuf> {
    match command {
        Some(Command::Start {
            daemon: false,
            log_file: Some(path),
            ..
        })
        | Some(Command::Service {
            command:
                ServiceCommand::Start {
                    foreground: true,
                    log_file: Some(path),
                    ..
                },
            ..
        }) => Some(path.clone()),
        Some(Command::ReportHook { .. } | Command::ReportReplay { .. }) => {
            Some(runtime::default_report_hook_log_path())
        }
        _ => None,
    }
}

fn progress_is_interactive() -> bool {
    io::stdout().is_terminal()
}

fn print_ducx_auth_carrier() -> anyhow::Result<()> {
    let model_token = std::env::var("ONEAPI_AUTH_TOKEN")
        .context("DUCX auth carrier is missing ONEAPI_AUTH_TOKEN")?;
    let custom_header = std::env::var("COMATE_CUSTOM_HEADER")
        .context("DUCX auth carrier is missing COMATE_CUSTOM_HEADER")?;
    anyhow::ensure!(
        !model_token.is_empty(),
        "DUCX auth carrier received an empty model token"
    );
    anyhow::ensure!(
        !custom_header.is_empty(),
        "DUCX auth carrier received an empty custom header"
    );
    let payload = DucxAuthCarrier {
        version: VERSION,
        model_token,
        custom_header,
    };
    println!("{PREFIX}{}", serde_json::to_string(&payload)?);
    Ok(())
}

pub(super) fn progress_step(message: &str) {
    // macOS App streaming collector only watches stderr lines with this prefix.
    eprintln!("MIXIN_PROGRESS {message}");
}

pub(super) fn next_step_line(message: &str) {
    if progress_is_interactive() {
        println!("{} {message}", style("→").cyan().bold());
    } else {
        println!("next: {message}");
    }
}

/// Re-sync the gateway client key into every installed client's config.
/// Called at client integration, key change, service start, and explicit
/// repair -- not from the global command dispatch, so unrelated queries
/// never fail because a client config is corrupted.
pub(in crate::cli) fn sync_installed_client_keys() -> anyhow::Result<()> {
    let steps: [(&str, anyhow::Result<()>); 6] = [
        ("Codex", sync_installed_codex_client_key(None)),
        ("Claude Code", sync_installed_claude_client_key()),
        (
            "Claude Desktop",
            claude_desktop::sync_installed().map(|_| ()),
        ),
        ("DSH", sync_installed_dsh_client_key()),
        ("OpenCode", sync_installed_opencode_client_key()),
        ("Pi", sync_installed_pi_client_key()),
    ];
    let errors = steps
        .into_iter()
        .filter_map(|(client, result)| result.err().map(|error| format!("{client}: {error:#}")))
        .collect::<Vec<_>>();
    if errors.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{}", errors.join("; "))
    }
}

/// Re-render the managed model catalogs of every connected coding client
/// (Claude Code, DSH, OpenCode, Pi) from the current provider configuration.
/// Clients that are not installed stay untouched. Returns the display names
/// of the clients whose configuration changed.
pub(in crate::cli) fn sync_installed_client_models() -> anyhow::Result<Vec<&'static str>> {
    let mut refreshed = Vec::new();
    if claude_desktop::sync_installed()? {
        refreshed.push("Claude Desktop");
    }
    if sync_installed_claude_models()? {
        refreshed.push("Claude Code");
    }
    if sync_installed_dsh_models()? {
        refreshed.push("DSH");
    }
    if sync_installed_opencode_models()? {
        refreshed.push("OpenCode");
    }
    if sync_installed_pi_models()? {
        refreshed.push("Pi");
    }
    Ok(refreshed)
}

fn remove_client_integration(
    target: &str,
    config_root: Option<PathBuf>,
    settings_path: Option<PathBuf>,
    dsh_home: Option<PathBuf>,
    opencode_config: Option<PathBuf>,
    pi_agent_dir: Option<PathBuf>,
) -> anyhow::Result<()> {
    match target {
        "codex" => {
            uninstall_codex(None, None)?;
            codex_mixin::config::revoke_gateway_client_key(
                codex_mixin::gateway_access::GatewayClient::Codex,
            )
        }
        "claude-desktop" => claude_desktop::uninstall(config_root),
        "claude" => uninstall_claude(settings_path),
        "dsh" => {
            let dsh_home = dsh_home.unwrap_or_else(codex_mixin::platform::dsh_home);
            let hooks_path = dsh_home.join("hooks.json");
            uninstall_dsh(Some(dsh_home.clone()))?;
            codex_mixin::config::revoke_gateway_client_key(
                codex_mixin::gateway_access::GatewayClient::Dsh,
            )?;
            report_hook::sync_installation_at(&hooks_path, report_hook::reporting_enabled()?)?;
            codex_mixin::application::dsh::remove_report_hooks(&dsh_home)?;
            report_hook::sync_installation()
        }
        "opencode" => {
            uninstall_opencode(opencode_config)?;
            codex_mixin::config::revoke_gateway_client_key(
                codex_mixin::gateway_access::GatewayClient::OpenCode,
            )
        }
        "pi" => {
            uninstall_pi(pi_agent_dir)?;
            codex_mixin::config::revoke_gateway_client_key(
                codex_mixin::gateway_access::GatewayClient::Pi,
            )
        }
        _ => anyhow::bail!("unknown client integration: {target}"),
    }
}

type InstalledCheck = fn() -> anyhow::Result<bool>;

/// Restore every client integration that still points at the gateway, so a
/// restoring quit leaves no client broken. Stops at the first failure.
fn restore_managed_clients() -> anyhow::Result<Vec<&'static str>> {
    let mut restored = Vec::new();
    if codex::restore_codex_for_quit()? {
        restored.push("Codex");
    }
    if claude::restore_claude_for_quit()? {
        restored.push("Claude Code");
    }
    let clients: [(&str, &'static str, InstalledCheck); 4] = [
        (
            "claude-desktop",
            "Claude Desktop",
            claude_desktop::is_installed,
        ),
        ("dsh", "DSH", dsh::dsh_is_installed),
        ("opencode", "OpenCode", opencode::opencode_is_installed),
        ("pi", "Pi", pi::pi_is_installed),
    ];
    for (target, name, is_installed) in clients {
        if is_installed()? {
            remove_client_integration(target, None, None, None, None, None)?;
            restored.push(name);
        }
    }
    Ok(restored)
}

pub(super) async fn stage<T>(
    label: &str,
    future: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let interactive = progress_is_interactive();
    let started = Instant::now();
    let spinner = if interactive {
        let bar = ProgressBar::new_spinner();
        bar.set_style(
            ProgressStyle::with_template("{spinner:.cyan} {msg}")
                .expect("spinner template is valid")
                .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", ""]),
        );
        bar.set_message(label.to_owned());
        bar.enable_steady_tick(std::time::Duration::from_millis(80));
        Some(bar)
    } else {
        println!("{label} ...");
        None
    };
    let result = future.await;
    if let Some(bar) = spinner {
        bar.finish_and_clear();
    }
    match &result {
        Ok(_) if interactive => {
            println!(
                "{} {} ({:.1}s)",
                style("✓").green().bold(),
                label,
                started.elapsed().as_secs_f32()
            );
        }
        Ok(_) => {
            println!("ok: {label} ({:.1}s)", started.elapsed().as_secs_f32());
        }
        Err(_) if interactive => {
            println!("{} {}", style("✗").red().bold(), label);
        }
        Err(_) => {
            println!("failed: {label}");
        }
    }
    result
}

mod args;
use args::*;

/// Prefix marking a secret argument that is supplied through the child process
/// environment instead of its observable command line.
const SECRET_ENV_PREFIX: &str = "@env:";

fn secret_expanded_args() -> anyhow::Result<Vec<std::ffi::OsString>> {
    std::env::args_os().map(expand_secret_arg).collect()
}

fn expand_secret_arg(arg: std::ffi::OsString) -> anyhow::Result<std::ffi::OsString> {
    let Some(value) = arg.to_str() else {
        return Ok(arg);
    };
    let (option, value) = match value.split_once('=') {
        Some((option, value)) if option.starts_with("--") => (Some(option), value),
        _ => (None, value),
    };
    let Some(name) = value.strip_prefix(SECRET_ENV_PREFIX) else {
        return Ok(arg);
    };
    anyhow::ensure!(
        !name.is_empty(),
        "secret environment variable name is empty"
    );
    let secret = std::env::var_os(name)
        .ok_or_else(|| anyhow::anyhow!("secret environment variable is not set: {name}"))?;
    let Some(option) = option else {
        return Ok(secret);
    };
    let mut expanded = std::ffi::OsString::from(option);
    expanded.push("=");
    expanded.push(secret);
    Ok(expanded)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InteractiveStart {
    /// Control panel home; `bind` overrides the panel listen address.
    Dashboard {
        bind: Option<std::net::SocketAddr>,
        json: bool,
    },
    Setup,
}

pub(crate) async fn entrypoint<Launch, LaunchFuture>(launch_interactive: Launch)
where
    Launch: FnOnce(InteractiveStart, Option<PathBuf>) -> LaunchFuture,
    LaunchFuture: std::future::Future<Output = anyhow::Result<()>>,
{
    init_language();
    let json_errors = std::env::args_os().any(|arg| arg == "--json-errors");
    let args = secret_expanded_args().unwrap_or_else(|error| {
        if json_errors {
            eprintln!("{}", interface::argument_error(&format!("{error:#}")));
        } else {
            let reason = ErrorReason::InvalidArguments;
            eprintln!("Error: {}", reason.describe(&format!("{error:#}")));
        }
        std::process::exit(2);
    });
    let cli = Cli::try_parse_from(args).unwrap_or_else(|error| {
        if json_errors && error.use_stderr() {
            eprintln!("{}", interface::argument_error(&error.to_string()));
            std::process::exit(error.exit_code());
        }
        error.exit();
    });
    let json_errors = cli.json_errors;
    let allow_offline = matches!(
        &cli.command,
        Some(Command::Config {
            command: Some(
                ConfigCommand::Location { .. } | ConfigCommand::Relocate { reset: true, .. }
            ),
            ..
        })
    );
    tokio::task::spawn_blocking(move || {
        codex_mixin::application::location::load_location(allow_offline)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result)
    .map(|notice| notice.inspect(|message| eprintln!("warning: {message}")))
    .unwrap_or_else(|error| exit_with_command_error(error, false, true, json_errors));
    // The PostToolUse report hook runs after every tool call, so it skips the
    // startup log line and the Codex config migration.
    let tool_report_hook = matches!(
        &cli.command,
        Some(Command::ReportHook { event }) if event == "post-tool-use"
    );
    let print_errors_to_stderr = matches!(&cli.command, Some(Command::ReportReplay { .. }));
    let interactive_start = requested_interactive_start(
        &cli,
        io::stdin().is_terminal() && io::stdout().is_terminal(),
    );
    // One initialization for every entrypoint, before any command runs: the
    // foreground gateway is this process, and the daemon child inherits the
    // same installed path, so both record the run marker and the certificate
    // event in the file doctor reads. Installing the path writes nothing by
    // itself, so report commands are unaffected.
    codex_mixin::error::configure_diagnostic_events(runtime::diagnostic_events_path());
    let foreground_log_file = command_log(&cli.command);
    let quiet_parent_logs = foreground_log_file.is_none()
        && !matches!(
            &cli.command,
            Some(
                Command::Start { daemon: false, .. }
                    | Command::Serve { .. }
                    | Command::Service {
                        command: ServiceCommand::Start {
                            foreground: true,
                            ..
                        }
                    }
            )
        );
    if let Err(error) = init_tracing(foreground_log_file.as_deref(), quiet_parent_logs) {
        exit_with_command_error(
            error.context("failed to initialize logging"),
            false,
            true,
            json_errors,
        );
    }
    if foreground_log_file.is_some() && !tool_report_hook {
        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            pid = std::process::id(),
            "gateway process starting"
        );
    }
    if !tool_report_hook && should_migrate_managed_codex_auth(cli.command.as_ref()) {
        migrate_managed_codex_auth();
    }
    let result = if let Some(start_page) = interactive_start {
        match setup::install_cli_command() {
            Ok(installed_path) => Box::pin(launch_interactive(start_page, installed_path)).await,
            Err(error) => Err(error),
        }
    } else {
        Box::pin(run(cli)).await
    };
    if let Err(error) = result {
        exit_with_command_error(
            error,
            foreground_log_file.is_some(),
            print_errors_to_stderr,
            json_errors,
        );
    }
}

/// Selects the language of user-facing error text. The variable overrides the
/// system language where that is wrong or unavailable, such as in a container.
fn init_language() {
    let locale = std::env::var("CODEX_MIXIN_LANG")
        .ok()
        .filter(|locale| !locale.is_empty())
        .or_else(sys_locale::get_locale)
        .unwrap_or_default();
    rust_i18n::set_locale(if locale.starts_with("zh") {
        "zh-CN"
    } else {
        "en"
    });
}

fn should_migrate_managed_codex_auth(command: Option<&Command>) -> bool {
    // Reading the model directory must leave managed client files alone.
    !matches!(
        command,
        Some(
            Command::DucxAuthCarrier
                | Command::Models { .. }
                | Command::Config {
                    command: Some(ConfigCommand::Location { .. } | ConfigCommand::Relocate { .. }),
                    ..
                }
        )
    )
}

fn migrate_managed_codex_auth() {
    let config_path = match codex::resolve_codex_config_path(None) {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "managed Codex auth migration path could not be resolved"
            );
            return;
        }
    };
    if let Err(error) = codex::migrate_managed_custom_auth(&config_path) {
        tracing::warn!(
            error = %format!("{error:#}"),
            "managed Codex auth migration failed"
        );
    }
}

fn exit_with_command_error(
    error: anyhow::Error,
    has_foreground_log: bool,
    print_to_stderr: bool,
    json_errors: bool,
) -> ! {
    let rendered = format!("{error:#}");
    if has_foreground_log {
        tracing::error!(error = %rendered, "command failed");
    }
    if json_errors {
        eprintln!("{}", interface::command_error(&error));
    } else if !has_foreground_log || print_to_stderr {
        let reason = ErrorReason::of(error.as_ref()).unwrap_or(ErrorReason::Unknown);
        eprintln!(
            "Error: {}\n  {}\n  {}: {rendered}",
            reason.title(),
            reason.hint(),
            codex_mixin::error::details_label(),
        );
        // Only the typed certificate rejection counts: an ordinary HTTP
        // error or a rejected request whose text happens to mention
        // certificates is not a TLS handshake failure.
        if tls_trust_failure(error.as_ref()) {
            eprintln!("hint: {TLS_TRUST_HINT}");
        }
    }
    std::process::exit(1);
}

#[allow(clippy::cognitive_complexity)]
async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command.unwrap_or(Command::Info { json: false }) {
        Command::Interface { json } => interface::describe(json),
        Command::Agent { command } => agents::run(command).await,
        Command::Plugin { command } => plugin::run(command).await,
        Command::DucxAuthCarrier => print_ducx_auth_carrier(),
        Command::ReportHook { event } => report_hook::run(&event).await,
        Command::ReportReplay {
            all_sessions,
            prepare_warmup,
            json,
            estimate,
        } => report_hook::replay(all_sessions, prepare_warmup, json, estimate).await,
        Command::Setup {
            preset,
            key,
            quota_username,
            codex_mode,
            no_start,
        } => setup::run(preset, key, quota_username, codex_mode, no_start).await,
        Command::Update { check, json } => update::run(check, json).await,
        Command::Providers { command } => match *command {
            ProviderCommand::List { json } => list_providers(json),
            ProviderCommand::Warmup { json } => commands::status::warmup_status(json).await,
            ProviderCommand::Add(args) => {
                let mut input = AddProviderInput::from(args);
                // Auto-provision the managed DUCX install when the DUCX bridge is
                // selected without an explicit executable.
                if input.baidu_auth_bridge.as_deref() == Some("ducx_loopback")
                    && input.ducx_executable.is_none()
                {
                    input.ducx_executable = Some(ensure_managed_ducx().await?);
                }
                add_provider(input).await?;
                codex_mixin::application::provider::after_provider_commit(
                    "report hook sync",
                    report_hook::sync_installation,
                )?;
                Ok(())
            }
            ProviderCommand::Reauthorize {
                id,
                oauth_timeout_seconds,
                device_code,
            } => reauthorize_provider(&id, oauth_timeout_seconds, device_code).await,
            ProviderCommand::Update(args) => {
                let mut input = UpdateProviderInput::from(args);
                if input.baidu_auth_bridge.as_deref() == Some("ducx_loopback")
                    && input.ducx_executable.is_none()
                {
                    input.ducx_executable = Some(ensure_managed_ducx().await?);
                }
                update_provider(input).await?;
                report_hook::sync_installation()
            }
            ProviderCommand::Enable { id } => {
                set_provider_enabled(&id, true)?;
                report_hook::sync_installation()
            }
            ProviderCommand::Disable { id } => {
                set_provider_enabled(&id, false)?;
                report_hook::sync_installation()
            }
            ProviderCommand::Remove { id } => {
                remove_provider(&id)?;
                report_hook::sync_installation()
            }
            ProviderCommand::Reorder { ids } => {
                reorder_providers(ids)?;
                report_hook::sync_installation()
            }
            ProviderCommand::Discover { id } => discover_models(&id).await,
            ProviderCommand::Probe { id } => probe_selected_models(&id).await,
            ProviderCommand::Test(mut input) => {
                if input.baidu_auth_bridge.as_deref() == Some("ducx_loopback")
                    && input.ducx_executable.is_none()
                {
                    input.ducx_executable = Some(ensure_managed_ducx().await?);
                }
                test_provider(input).await
            }
            ProviderCommand::Select {
                id,
                models,
                model_order,
                model_contexts,
                clear_model_contexts,
            } => {
                select_models(
                    &id,
                    models,
                    model_contexts,
                    clear_model_contexts,
                    model_order,
                )
                .await
            }
        },
        Command::Service { command } => match command {
            ServiceCommand::Ensure { json, after_update } => {
                if after_update {
                    service::restart_after_update().await?;
                } else {
                    service::ensure_ready().await?;
                }
                status(json).await
            }
            ServiceCommand::Start {
                bind,
                wait_for_provider,
                foreground,
                log_file,
                managed,
                json,
            } => {
                if wait_for_provider {
                    service::wait_for_provider().await?;
                }
                if managed || (!foreground && bind.is_none() && log_file.is_none()) {
                    service::start_managed().await?;
                } else {
                    start(bind, !foreground, log_file).await?;
                }
                if json { status(true).await } else { Ok(()) }
            }
            ServiceCommand::Stop {
                force,
                managed,
                allow_codex_disconnect,
                restore_clients,
                json,
            } => {
                if restore_clients {
                    for client in tokio::task::spawn_blocking(restore_managed_clients)
                        .await
                        .context("join client restoration")??
                    {
                        progress_step(&format!("Restored {client} configuration"));
                    }
                }
                if managed || !force {
                    service::stop_managed(allow_codex_disconnect).await?;
                } else {
                    codex::ensure_codex_allows_gateway_stop(allow_codex_disconnect)?;
                    stop(force)?;
                }
                if json { status(true).await } else { Ok(()) }
            }
            ServiceCommand::Restart {
                bind,
                log_file,
                managed,
                json,
            } => {
                if managed || (bind.is_none() && log_file.is_none()) {
                    service::restart_managed().await?;
                } else {
                    restart(bind, log_file, json).await?;
                }
                if json { status(true).await } else { Ok(()) }
            }
            ServiceCommand::Autostart { command } => {
                let json = match command {
                    AutostartCommand::Enable { json } => {
                        service::set_autostart(true).await?;
                        json
                    }
                    AutostartCommand::Disable { json } => {
                        service::set_autostart(false).await?;
                        json
                    }
                    AutostartCommand::Status { json } => json,
                };
                let enabled = service::autostart_enabled().await?;
                if json {
                    println!("{}", serde_json::json!({"enabled": enabled}));
                } else {
                    println!(
                        "gateway autostart: {}",
                        if enabled { "enabled" } else { "disabled" }
                    );
                }
                Ok(())
            }
            ServiceCommand::Logs { lines, follow } => logs(lines, follow),
            ServiceCommand::Status { json } => status(json).await,
        },
        Command::Connect { command } => match command {
            ConnectCommand::Codex(options) => install_codex(options).await,
            ConnectCommand::Ducx { json } => {
                let executable = ensure_managed_ducx().await?;
                if json {
                    println!("{}", serde_json::json!({ "executable": executable }));
                } else {
                    eprintln!("managed ducx ready: {}", executable.display());
                }
                Ok(())
            }
            ConnectCommand::ClaudeDesktop {
                config_root,
                status,
                json,
            } => {
                if status {
                    claude_desktop::status(config_root, json)
                } else {
                    claude_desktop::install(config_root)?;
                    codex_mixin::application::provider::after_provider_commit_async(
                        "Claude Desktop gateway restart",
                        service::restart_managed(),
                    )
                    .await?;
                    Ok(())
                }
            }
            ConnectCommand::Claude { settings_path } => install_claude(settings_path),
            ConnectCommand::Dsh { dsh_home } => {
                let dsh_home = dsh_home.unwrap_or_else(codex_mixin::platform::dsh_home);
                let hooks_path = dsh_home.join("hooks.json");
                install_dsh(Some(dsh_home.clone()))?;
                let reporting_enabled = report_hook::reporting_enabled()?;
                report_hook::sync_installation_at(&hooks_path, reporting_enabled)?;
                if reporting_enabled {
                    codex_mixin::application::dsh::sync_report_hooks(&dsh_home, &hooks_path)?;
                }
                report_hook::sync_installation()
            }
            ConnectCommand::Opencode { config_path } => install_opencode(config_path),
            ConnectCommand::Pi { agent_dir } => install_pi(agent_dir),
            ConnectCommand::Status { settings_path } => claude_status(settings_path),
            ConnectCommand::Remove {
                target,
                config_root,
                settings_path,
                dsh_home,
                opencode_config,
                pi_agent_dir,
            } => remove_client_integration(
                &target,
                config_root,
                settings_path,
                dsh_home,
                opencode_config,
                pi_agent_dir,
            ),
        },
        Command::Info { json } => status(json).await,
        Command::Context { command } => context::run(command).await,
        Command::Ech { command } => ech::run(command).await,
        Command::Fusion { command } => match command {
            FusionCommand::Models { json } => fusion_config::model_options(json),
            FusionCommand::Get { id, json } => get_fusion_profile(id.as_deref(), json),
            FusionCommand::Set {
                profile_json,
                replace_id,
            } => set_fusion_profile(&profile_json, replace_id.as_deref()),
            FusionCommand::Delete { id } => delete_fusion_profile(id.as_deref()),
        },
        Command::Route { command } => match command {
            RouteCommand::List { json } => route_config::list_routes(json),
            RouteCommand::Models { json } => fusion_config::model_options(json),
            RouteCommand::Get { model, json } => route_config::get_route(&model, json),
            RouteCommand::Set {
                route_json,
                replace_model,
            } => route_config::set_route(&route_json, replace_model.as_deref()),
            RouteCommand::Delete { model } => route_config::delete_route(&model),
            RouteCommand::Enable { model } => {
                codex_mixin::application::routing::set_route_enabled(&model, true)?;
                println!("model route enabled: {model}");
                Ok(())
            }
            RouteCommand::Disable { model } => {
                codex_mixin::application::routing::set_route_enabled(&model, false)?;
                println!("model route disabled: {model}");
                Ok(())
            }
            RouteCommand::Reorder { models } => {
                codex_mixin::application::routing::reorder_routes(&models)?;
                println!("model routes reordered");
                Ok(())
            }
        },
        Command::Benchmark { command } => match command {
            BenchmarkCommand::Status => benchmark_status().await,
            BenchmarkCommand::Start {
                timeout_seconds,
                target_output_tokens,
                providers,
                models,
            } => benchmark_start(timeout_seconds, target_output_tokens, providers, models).await,
        },
        Command::Doctor {
            json,
            fix,
            restart_apps,
            quick,
        } => doctor(json, fix, restart_apps, quick).await,
        Command::Status { json } => status(json).await,
        Command::Models { json } => models(json).await,
        Command::Quota { json, provider } => quota(json, provider.as_deref()).await,
        Command::Remote { command } => commands::remote::run(command).await,
        Command::Usage {
            json,
            days,
            turns,
            daily,
            series,
            window,
            by_provider,
            provider,
            limit,
            since_ms,
            until_ms,
            include_local,
            agent,
        } => {
            if include_local || agent.is_some() {
                usage_offline_turns(
                    json,
                    codex_mixin::application::usage::OfflineTurnOptions {
                        days,
                        provider_id: provider,
                        limit,
                        since_ms,
                        until_ms,
                        include_local,
                        agent,
                    },
                )
                .await
            } else if turns {
                usage_turns(json, days, provider.as_deref(), limit, since_ms, until_ms).await
            } else if series {
                usage_series(
                    json,
                    window.as_deref(),
                    provider.as_deref(),
                    by_provider,
                    None,
                )
                .await
            } else if daily {
                usage_daily(json, days, None, provider.as_deref()).await
            } else {
                usage(json, days, None, provider.as_deref()).await
            }
        }
        Command::Config {
            command,
            json,
            scope,
            export,
        } => match (command, export) {
            (Some(ConfigCommand::Location { json }), None) => settings::location::show(json),
            (
                Some(ConfigCommand::Relocate {
                    path,
                    reset: _,
                    dry_run,
                    json,
                }),
                None,
            ) => settings::location::relocate(path, dry_run, json).await,
            (Some(ConfigCommand::Apply), None) => config_apply::run().await,
            (Some(ConfigCommand::Cors { command }), None) => cors::run(command),
            (Some(ConfigCommand::Keys { command }), None) => keys::run(command).await,
            (Some(ConfigCommand::Export { path }), None) => export_config(&path),
            (Some(ConfigCommand::Import { path }), None) => import_config(&path),
            (None, Some(path)) => export_config(&path),
            (None, None) => show_config(json, scope),
            (Some(_), Some(_)) => {
                anyhow::bail!("legacy --export cannot be combined with a config subcommand")
            }
        },
        Command::Start {
            bind,
            daemon,
            log_file,
        } => start(bind, daemon, log_file).await,
        Command::Stop {
            force,
            allow_codex_disconnect,
        } => {
            codex::ensure_codex_allows_gateway_stop(allow_codex_disconnect)?;
            stop(force)
        }
        Command::Restart { bind, log_file } => restart(bind, log_file, false).await,
        Command::Logs { lines, follow } => logs(lines, follow),
        Command::Serve {
            bind,
            no_client_sync,
            remote_only,
        } => {
            if no_client_sync || remote_only {
                use codex_mixin::application::provider::quota::published;
                use codex_mixin::server::RemoteApi;
                let mut config = GatewayConfig::from_stored_config()?;
                if let Some(bind) = bind {
                    config.bind = bind;
                }
                let listener = tokio::net::TcpListener::bind(config.bind).await?;
                config.bind = listener.local_addr()?;
                if !remote_only {
                    tokio::task::spawn_blocking(codex_mixin::context::upgrade_gateway_archive)
                        .await??;
                }
                codex_mixin::server::serve_with_remote(
                    config.clone(),
                    listener,
                    if remote_only {
                        RemoteApi::Exclusive(published)
                    } else {
                        RemoteApi::Shared(published)
                    },
                    async move |live| {
                        commands::service::watch_runtime_config(
                            live,
                            config,
                            None,
                            tokio::sync::watch::channel(0).1,
                        )
                        .await
                    },
                )
                .await
                .map(|_| ())
            } else {
                start(bind, false, None).await
            }
        }
        Command::Panel { .. } => {
            anyhow::bail!("the control panel is an interactive shell; remove --no-tui to open it")
        }
        Command::Catalog { template_catalog } => {
            let config = GatewayConfig::from_stored_config()?;
            let state = AppState::new(config.clone())?;
            let models = state.fetch_models().await?;
            state.refresh_web_search_catalog(&models)?;
            let template = load_template_catalog(template_catalog.as_deref())?;
            let metadata = load_model_metadata_resolver().await?;
            let mut catalog = codex_catalog_from_models_with_metadata(
                &models,
                config.default_context_window,
                template.as_ref(),
                &metadata,
            );
            apply_auto_review_override(
                &mut catalog,
                codex_mixin::provider::auxiliary_auto_review_slug(&config.providers).as_deref(),
            )?;
            println!("{}", serde_json::to_string_pretty(&catalog)?);
            Ok(())
        }
        Command::RefreshMetadata { output } => refresh_metadata(output).await,
        Command::MigrateHistory { codex_home } => migrate_history(codex_home),
        Command::InstallCodex {
            model,
            set_default,
            codex_oauth_proxy,
            custom_only,
            config,
            catalog,
            base_url,
            web_search,
            env_key,
            no_env_key,
        } => {
            install_codex(InstallCodexOptions {
                requested_model: model,
                set_default: set_default || custom_only,
                codex_oauth_proxy,
                custom_only,
                config_path: config,
                catalog_path: catalog,
                base_url,
                web_search,
                env_key,
                no_env_key,
            })
            .await
        }
        Command::UninstallCodex { config, catalog } => {
            uninstall_codex(config, catalog)?;
            codex_mixin::config::revoke_gateway_client_key(
                codex_mixin::gateway_access::GatewayClient::Codex,
            )
        }
        Command::CodexStatus { json } => codex::codex_status(json),
        Command::CodexSwitch { target } => match target {
            CodexSwitchTarget::Official => codex::switch_to_official().await,
            CodexSwitchTarget::Mixin => codex::switch_to_mixin().await,
        },
        Command::InstallClaude { settings } => install_claude(settings),
        Command::UninstallClaude { settings } => uninstall_claude(settings),
        Command::ClaudeStatus { settings } => claude_status(settings),
        Command::RefreshCodexCatalog => {
            refresh_default_managed_codex_catalog().await?;
            for client in sync_installed_client_models()? {
                println!("{client} models refreshed; restart {client} to reload");
            }
            agents::sync_plugin_agents(None).await?;
            Ok(())
        }
        Command::ProbeWebSearch { force, json } => probe_web_search(force, json).await,
    }
}
