use std::io::{self, IsTerminal, Write};

use anyhow::Context;
use codex_mixin::application::provider::build::{AddProviderInput, UpdateProviderInput};
use codex_mixin::config::load_stored_config;
use codex_mixin::provider::{ProviderPreset, QuotaLogin};
use console::style;

use crate::cli::commands::connect::codex::{InstallCodexOptions, install_codex};
use crate::cli::commands::providers::{add_provider, discover_models_with_output, update_provider};
use crate::cli::commands::service::restart;
use crate::cli::ducx_setup::ensure_managed_ducx;
use crate::cli::{
    CliProviderPreset, SetupCodexMode, next_step_line, progress_is_interactive, stage,
};

pub(in crate::cli) use codex_mixin::platform::installation::install_cli_command;

pub(in crate::cli) fn read_secret(prompt: &str) -> anyhow::Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let value = read_secret_line_no_echo()?;
    println!();
    let value = value.trim().to_owned();
    if value.is_empty() {
        anyhow::bail!("API key cannot be empty")
    }
    Ok(value)
}

fn read_secret_line_no_echo() -> anyhow::Result<String> {
    read_terminal_line(false, || false)
}

pub(in crate::cli) fn read_terminal_line(
    echo: bool,
    cancelled: impl Fn() -> bool,
) -> anyhow::Result<String> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    use crossterm::terminal;

    terminal::enable_raw_mode().context("enable terminal raw mode for secret input")?;
    let result = (|| -> anyhow::Result<String> {
        let mut value = String::new();
        loop {
            anyhow::ensure!(!cancelled(), "terminal input cancelled");
            if !event::poll(std::time::Duration::from_millis(100))? {
                continue;
            }
            if let Event::Key(key) = event::read().context("read secret key event")? {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                match key.code {
                    KeyCode::Enter => break,
                    KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        anyhow::bail!("terminal input cancelled")
                    }
                    KeyCode::Char(character) => {
                        value.push(character);
                        if echo {
                            eprint!("{character}");
                        }
                    }
                    KeyCode::Backspace if value.pop().is_some() && echo => eprint!("\x08 \x08"),
                    _ => {}
                }
            }
        }
        Ok(value)
    })();
    terminal::disable_raw_mode().context("restore terminal mode after secret input")?;
    result
}

fn choose_setup_codex_mode(mode: Option<SetupCodexMode>) -> anyhow::Result<SetupCodexMode> {
    if let Some(mode) = mode {
        return Ok(mode);
    }
    if !io::stdin().is_terminal() {
        return Ok(SetupCodexMode::Skip);
    }
    println!("\nConnect Codex:");
    println!("  1. Official account mode - keep ChatGPT login, plugins, and cloud features");
    println!("  2. Custom models only - no official account required");
    println!("  3. Skip for now");
    print!("Choose [1-3]: ");
    io::stdout().flush()?;
    let mut choice = String::new();
    io::stdin().read_line(&mut choice)?;
    match choice.trim() {
        "1" => Ok(SetupCodexMode::Official),
        "2" => Ok(SetupCodexMode::Custom),
        "3" => Ok(SetupCodexMode::Skip),
        _ => anyhow::bail!("invalid Codex mode; choose 1, 2, or 3"),
    }
}

fn choose_setup_preset(preset: Option<CliProviderPreset>) -> anyhow::Result<CliProviderPreset> {
    if let Some(preset) = preset {
        return Ok(preset);
    }
    if !io::stdin().is_terminal() {
        anyhow::bail!(
            "provider preset is required in non-interactive mode; pass --preset <preset>\navailable presets: {}\nexample: codex-mixin setup --preset baidu-oneapi",
            ProviderPreset::available_presets_csv()
        );
    }
    println!("Choose a provider preset:");
    let presets: Vec<_> = ProviderPreset::ALL
        .into_iter()
        .filter(|p| *p != ProviderPreset::ChatGptApi)
        .collect();
    for (index, preset) in presets.iter().enumerate() {
        println!(
            "  {}. {} - {}",
            index + 1,
            preset.as_str(),
            preset.description()
        );
    }
    print!("Choose [1-{}]: ", presets.len());
    io::stdout().flush()?;
    let mut choice = String::new();
    io::stdin().read_line(&mut choice)?;
    let index = choice
        .trim()
        .parse::<usize>()
        .map_err(|_| anyhow::anyhow!("invalid preset choice; enter a number"))?;
    presets
        .get(index.saturating_sub(1))
        .copied()
        .filter(|_| index >= 1)
        .map(CliProviderPreset::from)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "invalid preset choice; choose a number between 1 and {}",
                presets.len()
            )
        })
}

fn resolve_setup_quota_username(
    provider_preset: ProviderPreset,
    quota_username: Option<String>,
) -> anyhow::Result<Option<String>> {
    let preset_spec = provider_preset.spec();
    if preset_spec.quota_login != QuotaLogin::Username {
        return Ok(quota_username);
    }
    let label = preset_spec.display_name;
    match quota_username.or_else(|| std::env::var("CODEX_MIXIN_QUOTA_USERNAME").ok()) {
        Some(username) if !username.trim().is_empty() => Ok(Some(username)),
        _ if io::stdin().is_terminal() => {
            print!("{label} quota username: ");
            io::stdout().flush()?;
            let mut username = String::new();
            io::stdin().read_line(&mut username)?;
            let username = username.trim().to_owned();
            if username.is_empty() {
                anyhow::bail!("{label} quota username cannot be empty")
            }
            Ok(Some(username))
        }
        _ => anyhow::bail!(
            "{label} quota username is required; pass --quota-username or set CODEX_MIXIN_QUOTA_USERNAME in non-interactive mode"
        ),
    }
}

pub(in crate::cli) async fn run(
    preset: Option<CliProviderPreset>,
    key: Option<String>,
    quota_username: Option<String>,
    codex_mode: Option<SetupCodexMode>,
    no_start: bool,
) -> anyhow::Result<()> {
    let preset = choose_setup_preset(preset)?.as_str();
    if no_start
        && matches!(
            codex_mode,
            Some(SetupCodexMode::Official | SetupCodexMode::Custom)
        )
    {
        anyhow::bail!("--no-start cannot be combined with Codex installation");
    }
    if let Some(target) = install_cli_command()? {
        let bin = target
            .parent()
            .context("installed CLI target has no parent directory")?;
        println!("CLI command installed: {}", target.display());
        println!(
            "Add {} to PATH if `codex-mixin` is not found.",
            bin.display()
        );
    }
    let provider_preset = ProviderPreset::parse(preset)?;
    let oauth = (provider_preset.supports_oauth_login() || provider_preset == ProviderPreset::Kiro)
        && key.as_deref().is_none_or(|key| key.trim().is_empty());
    let key = if oauth {
        String::new()
    } else if provider_preset == ProviderPreset::RemoteMixin {
        match key {
            Some(link) => link,
            None if io::stdin().is_terminal() => read_secret("Mixin pairing link: ")?,
            None => anyhow::bail!("provide the Mixin pairing link with --key @env:NAME"),
        }
    } else {
        match key.or_else(|| std::env::var("CODEX_MIXIN_API_KEY").ok()) {
            Some(key) if !key.trim().is_empty() => key,
            _ if io::stdin().is_terminal() => read_secret(&format!("API key for {preset}: "))?,
            _ => anyhow::bail!(
                "API key is required; pass --key or set CODEX_MIXIN_API_KEY in non-interactive mode"
            ),
        }
    };

    let preset_spec = provider_preset.spec();
    let quota_username = resolve_setup_quota_username(provider_preset, quota_username)?;

    let managed_auth_bridge = preset_spec.default_managed_auth_bridge;
    let ducx_executable = if managed_auth_bridge == Some("ducx_loopback") {
        Some(
            stage(
                "Preparing managed DUCX authentication",
                ensure_managed_ducx(),
            )
            .await?,
        )
    } else {
        None
    };
    let existing_provider = load_stored_config()?.and_then(|config| {
        config
            .providers
            .into_iter()
            .find(|provider| provider.id == preset)
    });
    let provider_id = if provider_preset == ProviderPreset::OpenAi {
        anyhow::ensure!(oauth, "the OpenAI preset requires ChatGPT OAuth");
        codex_mixin::application::provider::login::authorize_add(
            provider_preset,
            None,
            None,
            codex_mixin::provider::OAUTH_LOGIN_TIMEOUT_SECONDS,
            false,
            |url| super::management::show_oauth_url(provider_preset, url),
            super::management::show_device_code,
        )
        .await?;
        codex_mixin::application::provider::DEFAULT_ACCOUNT_PROVIDER_ID.to_owned()
    } else if let Some(existing_provider) =
        existing_provider.filter(|_| provider_preset != ProviderPreset::RemoteMixin)
    {
        anyhow::ensure!(
            existing_provider.preset_id.as_deref() == Some(preset),
            "provider {preset} already exists with another preset; choose another provider ID"
        );
        if oauth {
            if provider_preset.supports_oauth_login() {
                codex_mixin::application::provider::login::authorize_add(
                    provider_preset,
                    Some(&existing_provider),
                    None,
                    codex_mixin::provider::OAUTH_LOGIN_TIMEOUT_SECONDS,
                    false,
                    |url| super::management::show_oauth_url(provider_preset, url),
                    super::management::show_device_code,
                )
                .await?;
            }
            discover_models_with_output(&existing_provider.id, false).await?;
        } else {
            println!("Updating provider configuration: {preset}");
            update_provider(UpdateProviderInput {
                id: preset.to_owned(),
                key: Some(key),
                quota_username,
                baidu_auth_bridge: managed_auth_bridge.map(str::to_owned),
                ducx_executable,
                ..UpdateProviderInput::default()
            })
            .await?;
        }
        existing_provider.id
    } else {
        println!("Adding provider configuration: {preset}");
        add_provider(AddProviderInput {
            preset: preset.to_owned(),
            oauth_timeout_seconds: None,
            device_code: false,
            reauthorize: false,
            auxiliary_model_upstream: None,
            id: (provider_preset != ProviderPreset::RemoteMixin).then(|| preset.to_owned()),
            key: Some(key),
            aws_access_key_id: None,
            aws_secret_access_key: None,
            aws_session_token: None,
            aws_region: None,
            display_name: None,
            base_url: None,
            website_url: None,
            protocol: None,
            api_path: None,
            models_path: None,
            quota_url: None,
            quota_username,
            quota_workspace_id: None,
            quota_auth_cookie: None,
            quota_currency: None,
            quota_parser: None,
            gateway_key: None,
            static_models: Vec::new(),
            header_env: Vec::new(),
            baidu_auth_bridge: managed_auth_bridge.map(str::to_owned),
            ducx_executable,
            baidu_code_report: None,
        })
        .await?
    };
    stage(
        &format!("Refreshing provider models for {preset}"),
        discover_models_with_output(&provider_id, true),
    )
    .await?;
    println!("Provider models refreshed.");

    let executable = std::env::current_exe()?.display().to_string();
    if no_start {
        println!("Provider configured. Next: {executable} service start");
        return Ok(());
    }

    stage(
        "Restarting gateway with the new provider configuration",
        restart(None, None, true),
    )
    .await?;
    println!("Gateway is ready.");
    let codex_mode = choose_setup_codex_mode(codex_mode)?;
    match codex_mode {
        SetupCodexMode::Official => {
            install_codex(InstallCodexOptions {
                requested_model: None,
                set_default: false,
                codex_oauth_proxy: true,
                custom_only: false,
                config_path: None,
                catalog_path: None,
                base_url: None,
                web_search: "live".to_owned(),
                env_key: None,
                no_env_key: false,
            })
            .await?;
        }
        SetupCodexMode::Custom => {
            install_codex(InstallCodexOptions {
                requested_model: None,
                set_default: true,
                codex_oauth_proxy: false,
                custom_only: true,
                config_path: None,
                catalog_path: None,
                base_url: None,
                web_search: "live".to_owned(),
                env_key: None,
                no_env_key: false,
            })
            .await?;
        }
        SetupCodexMode::Skip => {
            println!("Gateway started.");
            next_step_line(&format!(
                "Connect Codex later: {executable} connect codex --codex-oauth-proxy"
            ));
        }
    }
    println!();
    if progress_is_interactive() {
        println!("{}", style("Setup complete").green().bold());
    } else {
        println!("Setup complete.");
    }
    next_step_line("Restart the Codex app, or start a new Codex CLI session");
    next_step_line(&format!("Check status: {executable} info"));
    next_step_line(&format!("Diagnose issues: {executable} doctor"));
    Ok(())
}
