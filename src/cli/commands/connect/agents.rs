use std::path::PathBuf;

use anyhow::Context;
use codex_mixin::application::agent_versions::{self, AGENT_VERSION_IDS};
use codex_mixin::application::agents::{agent_name, discover_plugin_agent, integration_status};
use codex_mixin::application::native_plugins::{
    enabled_agent_plugins, find_agent_plugin, find_installed_agent_plugin, plugin_agent_own_models,
    render_plugin_agent_patches,
};
use codex_mixin::clients::frameworks::plugin_agent;
use codex_mixin::plugin::PluginRuntimeKind;
use serde_json::{Value, json};

use crate::cli::args::{AgentCommand, AgentConnectMode, AgentLibraryKind, ConnectCommand};

pub(in crate::cli) async fn run(command: AgentCommand) -> anyhow::Result<()> {
    match command {
        AgentCommand::List { json } => {
            let workers = AGENT_VERSION_IDS
                .into_iter()
                .map(|id| tokio::task::spawn_blocking(move || snapshot(id)));
            let mut agents = Vec::new();
            for worker in futures_util::future::join_all(workers).await {
                agents.push(worker.context("agent inspection worker failed")??);
            }
            let plugin_agents = tokio::task::spawn_blocking(plugin_agent_snapshots)
                .await
                .context("plugin agent inspection worker failed")??;
            agents.extend(plugin_agents);
            output(&json!({"agents": agents}), json)
        }
        AgentCommand::Versions { json, refresh } => output(
            &json!({"agents": agent_versions::check_versions(refresh).await}),
            json,
        ),
        AgentCommand::Upgrade { id, all, json } => {
            if all {
                return upgrade_all(json).await;
            }
            let id = id.context("an agent id or --all is required")?;
            let cli = agent_versions::upgrade_agent(&id).await?;
            output(&json!({"id": id, "cli": cli}), json)
        }
        AgentCommand::Connect { id, mode } => connect(&id, mode).await,
        AgentCommand::Disconnect { id } => disconnect(&id).await,
        AgentCommand::Sync { id } => sync_plugin_agents(Some(&id)).await,
        AgentCommand::Library {
            id,
            kind,
            name,
            source,
            remove,
        } => {
            let plugin = find_installed_agent_plugin(&id)?
                .with_context(|| format!("unknown agent: {id}"))?;
            let cap = plugin
                .manifest
                .capabilities
                .agent
                .as_ref()
                .context("plugin does not declare an agent")?;
            let _lock = integration_lock()?;
            let _active = if remove {
                None
            } else {
                plugin.effect_guard(&codex_mixin::plugin_host::root()?)?
            };
            let manifest = plugin_agent::manifest_path(&cap.id, &crate::cli::runtime::state_dir())?;
            let kind = match kind {
                AgentLibraryKind::Instructions => "instructions",
                AgentLibraryKind::Mcp => "mcp",
                AgentLibraryKind::Skill => "skill",
            };
            plugin_agent::library_item(cap, &manifest, kind, &name, source.as_deref())
        }
        AgentCommand::Model {
            id,
            model,
            effort,
            own,
            json,
        } => {
            if let Some(plugin) = find_agent_plugin(&id)? {
                return plugin_agent_model(plugin, model.as_deref(), effort.as_deref(), own, json)
                    .await;
            }
            anyhow::ensure!(!own, "--own is available for plugin agents");
            let _lock = integration_lock()?;
            let (manifest, _) = integration_paths(&id)?;
            output(
                &codex_mixin::clients::frameworks::native_model(
                    &id,
                    &manifest,
                    model.as_deref(),
                    effort.as_deref(),
                )?,
                json,
            )
        }
        AgentCommand::Run { id, arguments } => run_agent(&id, &arguments).await,
        AgentCommand::Launch { id } => {
            let title = resolve_agent_display_name(&id)?;
            if id == "cursor-local" {
                codex_mixin::clients::frameworks::require_supported(&id)?;
            }
            let executable = std::env::current_exe()?;
            let directory = crate::cli::runtime::state_dir()
                .join("agent-launchers")
                .join(&id);
            codex_mixin::platform::ensure_owner_only_dir(&directory)?;
            codex_mixin::platform::open_terminal_window(&codex_mixin::platform::TerminalCommand {
                title: &title,
                script_directory: &directory,
                home: None,
                environment: &[],
                program: &executable,
                arguments: &["--no-tui", "agent", "run", &id],
            })?;
            Ok(())
        }
    }
}

async fn run_agent(id: &str, arguments: &[String]) -> anyhow::Result<()> {
    let (environment, model, program, launch_args) = if agent_name(id).is_ok() {
        let (environment, model) = if is_legacy(id) {
            (std::collections::BTreeMap::new(), None)
        } else {
            let id = id.to_owned();
            tokio::task::spawn_blocking(move || {
                let (manifest, _) = integration_paths(&id)?;
                codex_mixin::clients::frameworks::launch_environment(&id, &manifest)
            })
            .await
            .context("managed launch inspection worker failed")??
        };
        let program = if id == "cursor-local" {
            codex_mixin::platform::agent_cli::cursor_editor_program()?
        } else {
            PathBuf::from(
                agent_versions::discover_agent(id)?
                    .path
                    .context("agent executable is not installed")?,
            )
        };
        (environment, model, program, Vec::new())
    } else {
        let plugin = find_agent_plugin(id)?.with_context(|| format!("unknown agent: {id}"))?;
        let cap = plugin
            .manifest
            .capabilities
            .agent
            .context("plugin missing agent capability")?;
        let state_dir = crate::cli::runtime::state_dir();
        let plain = arguments.first().is_some_and(|token| {
            cap.launch
                .as_ref()
                .is_some_and(|launch| launch.plain.contains(token))
        });
        let (environment, cli_path, launch_args) = tokio::task::spawn_blocking(move || {
            let cli = discover_plugin_agent(&cap);
            if plain {
                return Ok((std::collections::BTreeMap::new(), cli.path, Vec::new()));
            }
            let manifest = plugin_agent::manifest_path(&cap.id, &state_dir)?;
            let (environment, model) = plugin_agent::launch_environment(&cap, &manifest)?;
            let launch_args = plugin_agent::launch_arguments(&cap, &manifest, model.as_deref())?;
            anyhow::Ok((environment, cli.path, launch_args))
        })
        .await
        .context("plugin agent launch inspection worker failed")??;
        let program = PathBuf::from(cli_path.context("agent executable is not installed")?);
        (environment, None, program, launch_args)
    };
    let mut command = codex_mixin::platform::launcher_command(&program);
    command.envs(environment);
    if id == "agy" {
        command.args([
            "--model",
            model.as_deref().context("managed AGY model is missing")?,
        ]);
    }
    command.args(launch_args).args(arguments);
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    let status = command
        .status()
        .await
        .context("start managed agent session")?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

fn output(value: &Value, json_output: bool) -> anyhow::Result<()> {
    if json_output {
        println!("{}", serde_json::to_string(value)?);
    } else {
        println!("{}", serde_json::to_string_pretty(value)?);
    }
    Ok(())
}

fn integration_paths(id: &str) -> anyhow::Result<(PathBuf, Option<PathBuf>)> {
    let stored = std::path::absolute(codex_mixin::config::stored_config_path())?;
    let path = match id {
        "codex" => crate::cli::commands::connect::codex::resolve_codex_config_path(None)?,
        "claude" => crate::cli::commands::connect::claude::resolve_claude_settings_path(None)?,
        "claude-desktop" => codex_mixin::platform::claude_desktop_config_root()?,
        "dsh" => std::path::absolute(codex_mixin::platform::dsh_home())?,
        "opencode" => {
            return Ok((
                crate::cli::commands::connect::opencode::resolve_opencode_config_path(None)?,
                Some(stored.with_file_name("opencode-api-key")),
            ));
        }
        "pi" => {
            return Ok((
                crate::cli::commands::connect::pi::resolve_pi_agent_dir(None)?.join("models.json"),
                Some(stored.with_file_name("pi-api-key")),
            ));
        }
        _ => {
            codex_mixin::clients::frameworks::manifest_path(id, &crate::cli::runtime::state_dir())?
        }
    };
    Ok((path, None))
}

fn snapshot(id: &str) -> anyhow::Result<Value> {
    let name = agent_name(id)?;
    let cli = agent_versions::discover_agent(id)?;
    let integration = match integration_paths(id) {
        Ok((path, _)) if id == "codex" => {
            crate::cli::commands::connect::codex::integration_status(&path)?
        }
        Ok((path, key)) if is_legacy(id) => integration_status(id, &path, key.as_deref())?,
        Ok((path, _)) => codex_mixin::clients::frameworks::status(id, &path)?,
        Err(error) => codex_mixin::clients::IntegrationStatus {
            state: "error",
            mode: None,
            detail: "Cannot resolve agent configuration paths.",
            error: Some(format!("{error:#}")),
        },
    };
    // Configuration presence and an installed program are independent facts.
    let detected = cli.path.is_some() || cli.app_path.is_some() || cli.app_version.is_some();
    Ok(
        json!({"id": id, "name": name, "detected": detected, "integration": integration, "cli": cli}),
    )
}

pub(in crate::cli) fn connected_agent_summary() -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut connected = Vec::new();
    let mut drifted = Vec::new();
    let mut errors = Vec::new();
    for id in AGENT_VERSION_IDS {
        let name = agent_name(id).unwrap_or(id);
        let status = match integration_paths(id) {
            Ok((path, _)) if id == "codex" => {
                crate::cli::commands::connect::codex::integration_status(&path)
            }
            Ok((path, key)) if is_legacy(id) => integration_status(id, &path, key.as_deref()),
            Ok((path, _)) => codex_mixin::clients::frameworks::status(id, &path),
            Err(error) => Err(error),
        };
        record_summary_status(name, status, &mut connected, &mut drifted, &mut errors);
    }
    if let Ok(plugins) = enabled_agent_plugins() {
        let state_dir = crate::cli::runtime::state_dir();
        for plugin in plugins {
            let Some(cap) = &plugin.manifest.capabilities.agent else {
                continue;
            };
            let status = plugin_agent::manifest_path(&cap.id, &state_dir)
                .and_then(|path| plugin_agent::status(cap, &path));
            record_summary_status(&cap.name, status, &mut connected, &mut drifted, &mut errors);
        }
    }
    (connected, drifted, errors)
}

fn record_summary_status(
    name: &str,
    status: anyhow::Result<codex_mixin::clients::IntegrationStatus>,
    connected: &mut Vec<String>,
    drifted: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    match status {
        Ok(item) if item.state == "managed" => connected.push(name.to_owned()),
        Ok(item) if item.state == "drift" => drifted.push(name.to_owned()),
        Ok(item) if item.state == "error" => {
            let reason = item.error.as_deref().unwrap_or(item.detail);
            errors.push(format!("{name}: {reason}"));
        }
        Ok(_) => {}
        Err(error) => errors.push(format!("{name}: {error:#}")),
    }
}

fn resolve_agent_display_name(id: &str) -> anyhow::Result<String> {
    if let Ok(name) = agent_name(id) {
        return Ok(name.to_owned());
    }
    if let Some(plugin) = find_agent_plugin(id)?
        && let Some(cap) = plugin.manifest.capabilities.agent
    {
        return Ok(cap.name);
    }
    agent_name(id).map(str::to_owned)
}

fn plugin_agent_snapshots() -> anyhow::Result<Vec<Value>> {
    let plugins = enabled_agent_plugins()?;
    let state_dir = crate::cli::runtime::state_dir();
    let mut out = Vec::with_capacity(plugins.len());
    for plugin in plugins {
        let Some(cap) = plugin.manifest.capabilities.agent else {
            continue;
        };
        let cli = discover_plugin_agent(&cap);
        let integration = match plugin_agent::manifest_path(&cap.id, &state_dir) {
            Ok(path) => plugin_agent::status(&cap, &path)?,
            Err(error) => codex_mixin::clients::IntegrationStatus {
                state: "error",
                mode: Some("plugin"),
                detail: "Cannot resolve plugin agent configuration paths.",
                error: Some(format!("{error:#}")),
            },
        };
        let detected = cli.path.is_some()
            || cli.app_path.is_some()
            || cli.app_version.is_some()
            || cap.detect_dir.as_ref().is_some_and(|directory| {
                codex_mixin::platform::home_dir_required()
                    .is_ok_and(|home| home.join(directory).is_dir())
            });
        out.push(json!({
            "id": cap.id,
            "name": cap.name,
            "plugin_id": plugin.manifest.id,
            "detected": detected,
            "integration": integration,
            "cli": cli,
            "aliases": cap.aliases,
            "user_agents": cap.user_agents,
            "icon": cap.icon,
            "notice": cap.notice,
            "library": cap.library,
            "selectable_model": cap.model.is_some(),
            "own_models": !cap.own_models.is_empty() || plugin.record.activation.as_ref().is_some_and(|activation| activation.accepted.contains("agent.own@1")),
        }));
    }
    Ok(out)
}

async fn plugin_agent_model(
    plugin: codex_mixin::plugin_host::LoadedPlugin,
    model: Option<&str>,
    effort: Option<&str>,
    own: bool,
    json_output: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        effort.is_none() || (!own && model.is_some()),
        "--effort requires a gateway model"
    );
    let cap = plugin
        .manifest
        .capabilities
        .agent
        .as_ref()
        .context("plugin does not declare an agent")?;
    let manifest = plugin_agent::manifest_path(&cap.id, &crate::cli::runtime::state_dir())?;
    if own {
        let declared_current = plugin_agent::current_model(cap, &manifest)?
            .filter(|selected| cap.own_models.iter().any(|entry| &entry.value == selected));
        let models = plugin_agent_own_models(&plugin, declared_current.as_deref()).await?;
        if let Some(model) = model {
            anyhow::ensure!(
                models.iter().any(|entry| entry.value == model),
                "unknown vendor-native model"
            );
            let disconnected = manifest.exists();
            if disconnected {
                disconnect_plugin_agent(plugin.clone()).await?;
            }
            let selection = (|| {
                let _lock = integration_lock()?;
                let _active = plugin.effect_guard(&codex_mixin::plugin_host::root()?)?;
                plugin_agent::select_own_model(cap, &manifest, model)
            })();
            selection.map_err(|source| {
                if disconnected {
                    codex_mixin::application::error::OperationError::AfterCommit {
                        stage: "select native agent model after disconnect",
                        source,
                    }
                    .into()
                } else {
                    source
                }
            })?;
        }
        let current = plugin_agent::current_model(cap, &manifest)?
            .filter(|selected| models.iter().any(|entry| &entry.value == selected));
        return output(
            &json!({"id": cap.id, "capability": "native_models", "model": current, "models": models, "notice": cap.notice}),
            json_output,
        );
    }
    let config = codex_mixin::config::GatewayConfig::from_stored_config()?;
    let models = collect_framework_models(&config, false)?;
    if let Some(model) = model {
        let selected = models
            .iter()
            .find(|entry| entry.id == model)
            .context("model is not in the gateway model catalog")?;
        anyhow::ensure!(
            effort.is_none_or(|effort| selected.efforts.iter().any(|entry| entry == effort)),
            "reasoning effort is not available for the selected model"
        );
        let _lock = integration_lock()?;
        let _active = plugin.effect_guard(&codex_mixin::plugin_host::root()?)?;
        plugin_agent::select_gateway_model(cap, &manifest, model, effort)?;
    }
    let current = plugin_agent::current_model(cap, &manifest)?.and_then(|selected| {
        let prefix = cap
            .model
            .as_ref()
            .map_or("", |binding| binding.prefix.as_str());
        let id = selected.strip_prefix(prefix)?;
        models
            .iter()
            .any(|entry| entry.id == id)
            .then(|| id.to_owned())
    });
    let models: Vec<_> = models
        .iter()
        .map(|entry| json!({"id": entry.id, "name": entry.name, "efforts": entry.efforts}))
        .collect();
    output(
        &json!({"id": cap.id, "capability": "gateway", "model": current, "effort": effort, "models": models, "notice": cap.notice}),
        json_output,
    )
}

async fn upgrade_all(json_output: bool) -> anyhow::Result<()> {
    let mut results = Vec::new();
    for entry in agent_versions::check_versions(true).await {
        if let Some(error) = &entry.cli.error {
            results.push(json!({"id": entry.id, "cli": entry.cli, "error": error}));
            continue;
        }
        if !entry.cli.update {
            continue;
        }
        crate::cli::progress_step(&format!("Upgrading {}", entry.id));
        match agent_versions::upgrade_agent(&entry.id).await {
            Ok(cli) => results.push(json!({"id": entry.id, "error": null, "cli": cli})),
            Err(error) => {
                let id = entry.id.clone();
                let cli = tokio::task::spawn_blocking(move || agent_versions::discover_agent(&id))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(entry.cli);
                results.push(json!({"id": entry.id, "cli": cli, "error": format!("{error:#}")}));
            }
        }
    }
    // A batch has explicit per-agent outcomes, including partial completion.
    output(&json!({"results": results}), json_output)
}

fn integration_lock() -> anyhow::Result<std::fs::File> {
    let directory = crate::cli::runtime::state_dir();
    std::fs::create_dir_all(&directory)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join("agent-integration.lock"))?;
    // The clients share gateway credentials/catalogs; serialize mutations.
    fs2::FileExt::try_lock_exclusive(&file)
        .context("another agent integration operation is running")?;
    Ok(file)
}

async fn connect(id: &str, mode: Option<AgentConnectMode>) -> anyhow::Result<()> {
    if agent_name(id).is_err() {
        if let Some(plugin) = find_agent_plugin(id)? {
            return connect_plugin_agent(plugin, mode).await;
        }
        agent_name(id)?;
    }
    if !is_legacy(id) {
        return connect_framework(id, mode).await;
    }
    let command = connect_command(id, mode)?;
    let _lock = integration_lock()?;
    crate::cli::commands::service::ensure_ready().await?;
    crate::cli::progress_step("Applying agent configuration");
    // Retain existing install/auth/reporting transactions instead of duplicating them.
    Box::pin(crate::cli::run(crate::cli::Cli {
        no_tui: true,
        json_errors: true,
        command: Some(crate::cli::Command::Connect { command }),
    }))
    .await?;
    verify_integration(id, "managed").await
}

fn connect_command(id: &str, mode: Option<AgentConnectMode>) -> anyhow::Result<ConnectCommand> {
    anyhow::ensure!(
        id == "codex" || mode.is_none(),
        "--mode applies only to Codex"
    );
    Ok(match id {
        "codex" => {
            let mode =
                mode.context("Codex requires --mode official-account or --mode custom-only")?;
            ConnectCommand::Codex(crate::cli::commands::connect::codex::InstallCodexOptions {
                requested_model: None,
                set_default: mode == AgentConnectMode::CustomOnly,
                codex_oauth_proxy: mode == AgentConnectMode::OfficialAccount,
                custom_only: mode == AgentConnectMode::CustomOnly,
                config_path: None,
                catalog_path: None,
                base_url: None,
                web_search: "live".to_owned(),
                env_key: None,
                no_env_key: false,
            })
        }
        "claude" => ConnectCommand::Claude {
            // Validate the active profile before starting a gateway or issuing a key.
            settings_path: Some(super::claude::resolve_claude_settings_path(None)?),
        },
        "claude-desktop" => ConnectCommand::ClaudeDesktop {
            config_root: None,
            status: false,
            json: false,
        },
        "dsh" => ConnectCommand::Dsh { dsh_home: None },
        "opencode" => ConnectCommand::Opencode { config_path: None },
        "pi" => ConnectCommand::Pi { agent_dir: None },
        _ => anyhow::bail!("unsupported agent: {id}"),
    })
}

async fn disconnect(id: &str) -> anyhow::Result<()> {
    if id == "cursor" {
        return tokio::task::spawn_blocking(|| {
            let _lock = integration_lock()?;
            codex_mixin::clients::frameworks::remove_retired_cursor(
                &crate::cli::runtime::state_dir(),
            )
        })
        .await
        .context("retired Cursor cleanup worker failed")?;
    }
    if agent_name(id).is_err() {
        if let Some(plugin) = find_installed_agent_plugin(id)? {
            return disconnect_plugin_agent(plugin).await;
        }
        agent_name(id)?;
    }
    if !is_legacy(id) {
        let (manifest, _) = integration_paths(id)?;
        let client = framework_client(id)?;
        let owned_id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            let _lock = integration_lock()?;
            // Manual native cleanup can outlive this command. Revoke access
            // before publishing its pending-removal state.
            if codex_mixin::clients::frameworks::revoke_key_before_remove(&owned_id) {
                codex_mixin::config::revoke_gateway_client_key(client.clone())?;
            }
            codex_mixin::clients::frameworks::remove(&owned_id, &manifest)?;
            codex_mixin::config::revoke_gateway_client_key(client)
        })
        .await
        .context("native disconnect worker failed")??;
        return verify_integration(id, "unmanaged").await;
    }
    let id = id.to_owned();
    let verified_id = id.clone();
    tokio::task::spawn_blocking(move || {
        let _lock = integration_lock()?;
        crate::cli::progress_step("Restoring agent configuration");
        crate::cli::remove_client_integration(&id, None, None, None, None, None)
    })
    .await
    .context("agent disconnect worker failed")??;
    // Do not use codex-switch official: it stops the shared gateway.
    verify_integration(&verified_id, "unmanaged").await
}

async fn verify_integration(id: &str, expected: &str) -> anyhow::Result<()> {
    let (path, key) = integration_paths(id)?;
    let owned_id = id.to_owned();
    let state = tokio::task::spawn_blocking(move || {
        if owned_id == "codex" {
            crate::cli::commands::connect::codex::integration_status(&path)
        } else if is_legacy(&owned_id) {
            integration_status(&owned_id, &path, key.as_deref())
        } else {
            codex_mixin::clients::frameworks::status(&owned_id, &path)
        }
    })
    .await
    .context("native status worker failed")??;
    if (expected == "managed" && state.state == "pending")
        || (expected == "unmanaged" && state.state == "pending_removal")
    {
        crate::cli::progress_step(state.detail);
        return Ok(());
    }
    anyhow::ensure!(
        state.state == expected || (expected == "unmanaged" && state.state == "unsupported"),
        "{id} integration did not become {expected}: {}",
        state.error.as_deref().unwrap_or(state.detail)
    );
    crate::cli::progress_step("Agent configuration verified");
    Ok(())
}

fn is_legacy(id: &str) -> bool {
    codex_mixin::application::agents::manifest(id).is_some()
}

fn framework_client(id: &str) -> anyhow::Result<codex_mixin::gateway_access::GatewayClient> {
    let id = AGENT_VERSION_IDS
        .into_iter()
        .find(|known| *known == id)
        .context("unknown framework client")?;
    Ok(codex_mixin::gateway_access::GatewayClient::framework(id))
}

async fn connect_framework(id: &str, mode: Option<AgentConnectMode>) -> anyhow::Result<()> {
    use codex_mixin::clients::frameworks;
    anyhow::ensure!(mode.is_none(), "--mode applies only to Codex");
    frameworks::require_supported(id)?;
    let _lock = integration_lock()?;
    let (manifest, _) = integration_paths(id)?;
    let inspected_id = id.to_owned();
    let inspected_path = manifest.clone();
    if tokio::task::spawn_blocking(move || frameworks::status(&inspected_id, &inspected_path))
        .await
        .context("native status worker failed")??
        .state
        == "managed"
    {
        return Ok(());
    }
    if frameworks::is_native_models(id) {
        frameworks::install(id, &manifest, "", "", &[])?;
        return verify_integration(id, "managed").await;
    }
    // Resolve an automatic listener port before persisting a client endpoint.
    crate::cli::commands::service::ensure_ready().await?;
    let client = framework_client(id)?;
    let id_owned = id.to_owned();
    tokio::task::spawn_blocking(move || {
        codex_mixin::application::client::install_with_client_key(client.clone(), || {
            let config = codex_mixin::config::GatewayConfig::from_stored_config()?;
            let bind = crate::cli::runtime::effective_gateway_bind(&config)?;
            let models = collect_framework_models(
                &config,
                frameworks::spec(&id_owned)?.qualify_official_models,
            )?;
            frameworks::install(
                &id_owned,
                &manifest,
                &format!("http://{bind}"),
                &config.require_client_key(client)?,
                &models,
            )
        })
    })
    .await
    .context("framework install worker failed")??;
    crate::cli::commands::service::ensure_ready().await?;
    verify_integration(id, "managed").await
}

async fn connect_plugin_agent(
    plugin: codex_mixin::plugin_host::LoadedPlugin,
    mode: Option<AgentConnectMode>,
) -> anyhow::Result<()> {
    anyhow::ensure!(mode.is_none(), "--mode applies only to Codex");
    let cap = plugin
        .manifest
        .capabilities
        .agent
        .clone()
        .context("plugin does not declare agent capability")?;
    let _lock = integration_lock()?;
    let client = codex_mixin::gateway_access::GatewayClient::framework(cap.id.clone());
    let manifest = plugin_agent::manifest_path(&cap.id, &crate::cli::runtime::state_dir())?;
    let cap_check = cap.clone();
    let manifest_check = manifest.clone();
    if tokio::task::spawn_blocking(move || plugin_agent::status(&cap_check, &manifest_check))
        .await
        .context("plugin agent status worker failed")??
        .state
        == "managed"
    {
        anyhow::ensure!(
            codex_mixin::config::gateway_client_key_exists(client)?,
            "gateway client key for {} is missing; disconnect and reconnect",
            cap.id
        );
        crate::cli::commands::service::ensure_ready().await?;
        return Ok(());
    }
    crate::cli::commands::service::ensure_ready().await?;
    let cap_install = cap.clone();
    let manifest_install = manifest.clone();
    let client_for_install = client.clone();
    let cap_verify = cap.clone();
    let manifest_verify = manifest.clone();
    let cap_rollback = cap.clone();
    let manifest_rollback = manifest.clone();
    let cap_id_for_err = cap.id.clone();
    codex_mixin::application::client::install_and_verify_with_client_key_async(
        client,
        move || async move {
            let (base, key, models) = tokio::task::spawn_blocking(move || {
                let config = codex_mixin::config::GatewayConfig::from_stored_config()?;
                let bind = crate::cli::runtime::effective_gateway_bind(&config)?;
                let models = collect_framework_models(&config, false)?;
                let key = config.require_client_key(client_for_install)?;
                anyhow::Ok((format!("http://{bind}"), key, models))
            })
            .await
            .context("plugin agent config worker failed")??;
            let settings = codex_mixin::plugin_host::effective_settings(
                &plugin.manifest,
                &plugin.record.settings,
            );
            match plugin.manifest.runtime.kind {
                PluginRuntimeKind::Declarative => tokio::task::spawn_blocking(move || {
                    let _active = plugin.effect_guard(&codex_mixin::plugin_host::root()?)?;
                    plugin_agent::install_declarative(
                        &cap_install,
                        &settings,
                        &manifest_install,
                        &base,
                        &key,
                        &models,
                    )
                })
                .await
                .context("plugin agent declarative install worker failed")??,
                PluginRuntimeKind::NodeStdio => {
                    let rendered = render_plugin_agent_patches(&plugin, &base, &models).await?;
                    tokio::task::spawn_blocking(move || {
                        let _active = plugin.effect_guard(&codex_mixin::plugin_host::root()?)?;
                        plugin_agent::install_rendered(
                            &cap_install,
                            rendered,
                            &settings,
                            &manifest_install,
                            &base,
                            &key,
                            &models,
                        )
                    })
                    .await
                    .context("plugin agent scripted install worker failed")??
                }
            }
            Ok(())
        },
        move || async move {
            crate::cli::commands::service::ensure_ready().await?;
            let state = tokio::task::spawn_blocking(move || {
                plugin_agent::status(&cap_verify, &manifest_verify)
            })
            .await
            .context("plugin agent status worker failed")??;
            anyhow::ensure!(
                state.state == "managed",
                "{} integration did not become managed: {}",
                cap_id_for_err,
                state.error.as_deref().unwrap_or(state.detail)
            );
            Ok(())
        },
        move || async move {
            tokio::task::spawn_blocking(move || {
                plugin_agent::remove(&cap_rollback, &manifest_rollback)
            })
            .await
            .context("plugin agent rollback worker failed")?
        },
    )
    .await?;
    crate::cli::progress_step("Agent configuration verified");
    Ok(())
}

pub(in crate::cli) async fn sync_plugin_agents(filter: Option<&str>) -> anyhow::Result<()> {
    let _lock = integration_lock()?;
    let plugins = if let Some(id) = filter {
        vec![find_agent_plugin(id)?.with_context(|| format!("unknown agent: {id}"))?]
    } else {
        enabled_agent_plugins()?
    };
    let state_dir = crate::cli::runtime::state_dir();
    for plugin in plugins {
        let cap = plugin
            .manifest
            .capabilities
            .agent
            .clone()
            .context("plugin does not declare an agent")?;
        let manifest = plugin_agent::manifest_path(&cap.id, &state_dir)?;
        if !manifest.exists() {
            continue;
        }
        let client = codex_mixin::gateway_access::GatewayClient::framework(cap.id.clone());
        let (base, key, models) = tokio::task::spawn_blocking(move || {
            let config = codex_mixin::config::GatewayConfig::from_stored_config()?;
            let bind = crate::cli::runtime::effective_gateway_bind(&config)?;
            let key = config.require_client_key(client)?;
            anyhow::Ok((
                format!("http://{bind}"),
                key,
                collect_framework_models(&config, false)?,
            ))
        })
        .await
        .context("agent catalog worker failed")??;
        let rendered = if plugin.manifest.runtime.kind == PluginRuntimeKind::NodeStdio {
            Some(render_plugin_agent_patches(&plugin, &base, &models).await?)
        } else {
            None
        };
        tokio::task::spawn_blocking(move || {
            let _active = plugin.effect_guard(&codex_mixin::plugin_host::root()?)?;
            let settings = codex_mixin::plugin_host::effective_settings(
                &plugin.manifest,
                &plugin.record.settings,
            );
            if let Some(rendered) = rendered {
                plugin_agent::install_rendered(
                    &cap, rendered, &settings, &manifest, &base, &key, &models,
                )
            } else {
                plugin_agent::install_declarative(&cap, &settings, &manifest, &base, &key, &models)
            }
        })
        .await
        .context("apply agent catalog worker failed")??;
    }
    Ok(())
}

async fn disconnect_plugin_agent(
    plugin: codex_mixin::plugin_host::LoadedPlugin,
) -> anyhow::Result<()> {
    let cap = plugin
        .manifest
        .capabilities
        .agent
        .context("plugin does not declare agent capability")?;
    let manifest = plugin_agent::manifest_path(&cap.id, &crate::cli::runtime::state_dir())?;
    let cap_remove = cap.clone();
    let manifest_remove = manifest.clone();
    tokio::task::spawn_blocking(move || {
        let _lock = integration_lock()?;
        plugin_agent::remove(&cap_remove, &manifest_remove)?;
        codex_mixin::config::revoke_gateway_client_key(
            codex_mixin::gateway_access::GatewayClient::framework(cap_remove.id),
        )
    })
    .await
    .context("plugin agent disconnect worker failed")??;
    let state = tokio::task::spawn_blocking(move || plugin_agent::status(&cap, &manifest))
        .await
        .context("plugin agent status worker failed")??;
    anyhow::ensure!(
        state.state == "unmanaged",
        "plugin agent integration did not become unmanaged: {}",
        state.error.as_deref().unwrap_or(state.detail)
    );
    crate::cli::progress_step("Agent configuration verified");
    Ok(())
}

fn collect_framework_models(
    config: &codex_mixin::config::GatewayConfig,
    qualify_official_models: bool,
) -> anyhow::Result<Vec<codex_mixin::clients::frameworks::FrameworkModel>> {
    let mut models = Vec::new();
    for provider in config.providers.iter().filter(|p| p.enabled) {
        for selected in provider.effective_selected_models() {
            let Some(model) = provider.cached_models.iter().find(|m| m.id == selected) else {
                continue;
            };
            let name = codex_mixin::provider::provider_model_display_name(model, provider);
            models.push(framework_model(
                codex_mixin::provider::catalog_model_slug(&selected, &provider.id),
                name,
                model,
                config,
                provider.protocol,
            ));
        }
    }
    for model in crate::cli::commands::providers::official_models::selected_official_models(config)?
    {
        // Match /v1/models for opt-in clients without changing saved aliases elsewhere.
        let slug = if qualify_official_models {
            let provider = config
                .default_openai_provider()
                .context("missing default OpenAI provider")?;
            let slug = codex_mixin::provider::catalog_model_slug(&model.id, &provider.id);
            if models.iter().any(|entry| entry.id == slug) {
                continue;
            }
            slug
        } else {
            model.id.clone()
        };
        models.push(framework_model(
            slug,
            model
                .display_name
                .clone()
                .unwrap_or_else(|| model.id.clone()),
            &model,
            config,
            codex_mixin::provider::ProviderProtocol::OpenAiResponses,
        ));
    }
    for route in config.route_models() {
        models.push(framework_model(
            route.id.clone(),
            route.id.clone(),
            &route,
            config,
            codex_mixin::provider::ProviderProtocol::OpenAiResponses,
        ));
    }
    Ok(models)
}

fn framework_model(
    id: String,
    name: String,
    model: &codex_mixin::provider::ProviderModel,
    config: &codex_mixin::config::GatewayConfig,
    protocol: codex_mixin::provider::ProviderProtocol,
) -> codex_mixin::clients::frameworks::FrameworkModel {
    let context = model
        .context_window
        .unwrap_or(config.default_context_window);
    let reasoning = if model.supports_thinking == Some(false) {
        None
    } else {
        codex_mixin::protocol::model_reasoning::resolve_model_reasoning(
            &model.id,
            model.supports_thinking,
        )
    };
    codex_mixin::clients::frameworks::FrameworkModel {
        id,
        name,
        ratio: model.ratio.clone(),
        context_window: context,
        max_tokens: model
            .max_output_tokens
            .unwrap_or(config.default_max_tokens)
            .min(context),
        supports_image: model.supports_image.unwrap_or(false),
        protocol: model.protocol.unwrap_or(protocol),
        efforts: reasoning
            .map(|c| {
                c.supported_levels
                    .iter()
                    .filter(|l| l.effort != "ultra")
                    .map(|l| l.effort.to_owned())
                    .collect()
            })
            .unwrap_or_default(),
        default_effort: reasoning.map(|c| c.default_effort.to_owned()),
    }
}
