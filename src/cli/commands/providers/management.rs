use std::io::IsTerminal;

use anyhow::Context;
use codex_mixin::application::provider::after_provider_commit;
use codex_mixin::application::provider::discovery::{
    apply_inferred_custom_endpoint, detect_custom_provider_protocol,
};
use codex_mixin::provider::{ProviderModelSource, ProviderPreset};

use codex_mixin::application::error::OperationError;

use codex_mixin::application::provider::build::{AddProviderInput, UpdateProviderInput};

use crate::cli::commands::providers::{discover_models_with_output, sync_imagegen_skill};

pub(crate) async fn add_provider(options: AddProviderInput) -> anyhow::Result<String> {
    let mut shutdown = codex_mixin::platform::ShutdownSignal::install()?;
    tokio::select! {
        result = add_provider_inner(options) => result,
        _ = shutdown.recv() => anyhow::bail!("provider addition cancelled; refresh to check any completed steps"),
    }
}

async fn add_provider_inner(options: AddProviderInput) -> anyhow::Result<String> {
    let preset = codex_mixin::provider::ProviderPreset::parse(&options.preset)?;
    if preset == ProviderPreset::RemoteMixin {
        anyhow::ensure!(
            options.base_url.is_none()
                && options.protocol.is_none()
                && options.api_path.is_none()
                && options.models_path.is_none()
                && options.quota_url.is_none()
                && options.static_models.is_empty()
                && options.header_env.is_empty()
                && options.gateway_key.is_none(),
            "remote Mixin uses the address and models from the pairing link"
        );
        let link = options
            .key
            .context("remote Mixin requires a pairing link")?;
        let (id, count) = super::join_remote(&link, options.id, options.display_name).await?;
        println!("provider added: {id}");
        println!("provider models refreshed: {id} ({count} available)");
        return Ok(id);
    }
    let timeout = options
        .oauth_timeout_seconds
        .unwrap_or(codex_mixin::provider::OAUTH_LOGIN_TIMEOUT_SECONDS);
    let device_code = options.device_code;
    anyhow::ensure!(
        !device_code || matches!(preset, ProviderPreset::OpenAi | ProviderPreset::Copilot),
        "--device-code is supported by the openai and copilot presets"
    );
    if preset == codex_mixin::provider::ProviderPreset::OpenAi {
        anyhow::ensure!(
            options
                .key
                .as_deref()
                .is_none_or(|key| key.trim().is_empty())
                && options.base_url.is_none()
                && options.protocol.is_none()
                && options.api_path.is_none()
                && options.aws_access_key_id.is_none()
                && options.aws_secret_access_key.is_none()
                && options.aws_session_token.is_none()
                && options.models_path.is_none()
                && options.header_env.is_empty(),
            "the OpenAI OAuth preset uses the official account and endpoint"
        );
        anyhow::ensure!(
            !options.reauthorize
                && options.id.as_deref()
                    != Some(codex_mixin::application::provider::DEFAULT_ACCOUNT_PROVIDER_ID),
            "to sign into an existing OpenAI provider, run providers reauthorize <id>"
        );
    }
    let reauthorize = options.reauthorize;
    let mut prepared = codex_mixin::application::provider::build::create_provider(options)?;
    let reuse_local_login = has_reusable_local_login(preset, &prepared.provider);
    let browser_oauth = preset.supports_oauth_login()
        && prepared.provider.auth.api_key.trim().is_empty()
        && (device_code || reauthorize || !reuse_local_login);
    if browser_oauth {
        let existing = codex_mixin::config::effective_stored_config()?
            .providers
            .into_iter()
            .find(|provider| provider.id == prepared.id);
        if reauthorize && let Some(existing) = existing.as_ref() {
            anyhow::ensure!(
                existing.preset_id.as_deref() == Some(preset.as_str()),
                "provider {} uses a different preset",
                prepared.id
            );
            codex_mixin::application::provider::login::authorize_add(
                preset,
                Some(existing),
                None,
                timeout,
                device_code,
                |url| show_oauth_url(preset, url),
                show_device_code,
            )
            .await?;
            discover_models_with_output(&prepared.id, false)
                .await
                .map_err(|source| OperationError::AfterCommit {
                    stage: "OAuth model discovery",
                    source,
                })?;
            println!("provider authorized: {}", prepared.id);
            return Ok(prepared.id);
        }
        anyhow::ensure!(
            !reauthorize || existing.is_some() || prepared.provider.is_legacy_oauth_instance(),
            "provider {} not found; add it without --reauthorize",
            prepared.id
        );
        anyhow::ensure!(
            existing.is_none(),
            "provider {} already exists; choose a different provider ID",
            prepared.id
        );
    }
    let mut detected_protocol = None;
    let mut protocol_probe_error = None;
    if prepared.should_probe_protocol {
        match detect_custom_provider_protocol(&prepared.provider).await {
            Ok(Some(endpoint)) => {
                detected_protocol = Some(
                    crate::cli::commands::providers::protocol_name(endpoint.protocol).to_owned(),
                );
                apply_inferred_custom_endpoint(&mut prepared.provider, endpoint);
            }
            Ok(None) => {}
            Err(error) => protocol_probe_error = Some(error),
        }
    }
    let configured_protocol =
        crate::cli::commands::providers::protocol_name(prepared.provider.protocol);
    let id = if browser_oauth {
        codex_mixin::application::provider::login::authorize_add(
            preset,
            None,
            Some((prepared.provider, prepared.gateway_api_key)),
            timeout,
            device_code,
            |url| show_oauth_url(preset, url),
            show_device_code,
        )
        .await?;
        prepared.id
    } else {
        codex_mixin::application::provider::add_provider(
            prepared.provider,
            prepared.gateway_api_key,
            prepared
                .generated_id_base
                .as_deref()
                .filter(|_| !reuse_local_login),
        )?
    };
    after_provider_commit("imagegen skill sync", sync_imagegen_skill)?;
    println!("provider added: {id}");
    if let Some(protocol) = detected_protocol {
        println!("provider protocol detected: {id} ({protocol})");
    }
    if let Some(error) = protocol_probe_error {
        eprintln!(
            "provider protocol detection failed for {id}; keeping {configured_protocol}: {error:#}",
        );
    }
    let changes = match discover_models_with_output(&id, false).await {
        Ok(changes) => changes,
        Err(source) => {
            return Err(OperationError::AfterCommit {
                stage: "model discovery",
                source,
            }
            .into());
        }
    };
    if !changes.auto_selected.is_empty() {
        super::models::sync_model_clients().await?;
    }
    Ok(id)
}

pub(crate) async fn reauthorize_provider(
    id: &str,
    timeout: u64,
    device_code: bool,
) -> anyhow::Result<()> {
    use codex_mixin::application::provider::{login, resolve_provider_id, runtime_providers};

    let config = codex_mixin::config::effective_stored_config()?;
    let stored_id = resolve_provider_id(&config, id);
    let (existing, draft) = if let Some(stored_id) = stored_id {
        (
            config
                .providers
                .into_iter()
                .find(|provider| provider.id == stored_id),
            None,
        )
    } else {
        // A locally discovered provider can appear before its first config
        // write. Save the new owned login and its provider together.
        let draft = runtime_providers(config.providers)?
            .into_iter()
            .find(|provider| provider.id == id && provider.discovered_credential.is_some())
            .map(|mut provider| {
                provider.discovered_credential = None;
                provider.auth.api_key.clear();
                (provider, None)
            });
        (None, draft)
    };
    let provider = existing
        .as_ref()
        .or_else(|| draft.as_ref().map(|(provider, _)| provider))
        .with_context(|| format!("unknown provider: {id}"))?;
    let preset = ProviderPreset::parse(provider.preset_id.as_deref().unwrap_or("custom"))?;
    anyhow::ensure!(
        preset.supports_oauth_login(),
        "provider {id} does not use OAuth"
    );
    anyhow::ensure!(
        !device_code || matches!(preset, ProviderPreset::OpenAi | ProviderPreset::Copilot),
        "--device-code is supported by the openai and copilot presets"
    );
    login::authorize_add(
        preset,
        existing.as_ref(),
        draft,
        timeout,
        device_code,
        |url| show_oauth_url(preset, url),
        show_device_code,
    )
    .await?;
    discover_models_with_output(id, false)
        .await
        .map_err(|source| OperationError::AfterCommit {
            stage: "OAuth model discovery",
            source,
        })?;
    println!("provider authorized: {id}");
    Ok(())
}

fn has_reusable_local_login(
    preset: ProviderPreset,
    provider: &codex_mixin::provider::ProviderDefinition,
) -> bool {
    provider.is_legacy_oauth_instance()
        && match preset {
            ProviderPreset::Agy => {
                codex_mixin::application::provider::local_agy_login_available(preset)
            }
            ProviderPreset::GeminiCli | ProviderPreset::Copilot => {
                provider.has_configured_credentials()
            }
            _ => false,
        }
}

pub(super) fn show_oauth_url(preset: ProviderPreset, url: &str) {
    crate::cli::progress_step(&format!("Open this URL to authorize: {url}"));
    if !std::io::stdin().is_terminal() {
        return;
    }
    let paste = if preset == ProviderPreset::ClaudeCode {
        "If Claude sends you an authorization code, paste it into this terminal as shown, including any #state suffix."
    } else {
        "If the browser callback cannot connect, paste its complete URL into this terminal."
    };
    crate::cli::progress_step(paste);
}

pub(super) fn show_device_code(url: &str, code: &str) {
    crate::cli::progress_step(&format!("Open {url} and enter this code: {code}"));
}

pub(crate) async fn update_provider(options: UpdateProviderInput) -> anyhow::Result<()> {
    let mut prepared =
        codex_mixin::application::provider::build::update_provider_from_input(options)?;
    let id = prepared.id.clone();
    let mut detected_protocol = None;
    let mut protocol_probe_error = None;
    if prepared.should_probe_protocol {
        match detect_custom_provider_protocol(&prepared.provider).await {
            Ok(Some(endpoint)) => {
                detected_protocol = Some(
                    crate::cli::commands::providers::protocol_name(endpoint.protocol).to_owned(),
                );
                codex_mixin::application::provider::commit_detected_endpoint(
                    &id,
                    &prepared.provider,
                    endpoint.base_url,
                    endpoint.protocol,
                    endpoint.api_path,
                    endpoint.models_path,
                )?;
                prepared.provider = codex_mixin::application::provider::provider_for_refresh(&id)?;
            }
            Ok(None) => {}
            Err(error) => protocol_probe_error = Some(error),
        }
    }
    after_provider_commit("imagegen skill sync", sync_imagegen_skill)?;
    println!("provider updated: {id}");
    if let Some(protocol) = detected_protocol {
        println!("provider protocol detected: {id} ({protocol})");
    }
    if let Some(error) = protocol_probe_error {
        eprintln!(
            "provider protocol detection failed for {id}; keeping the configured endpoint: {error:#}"
        );
    }
    if prepared.should_refresh_capabilities
        && prepared.provider.model_source != ProviderModelSource::BaiduOneApi
    {
        discover_models_with_output(&id, false)
            .await
            .map_err(|source| OperationError::AfterCommit {
                stage: "model discovery",
                source,
            })?;
    }
    Ok(())
}

pub(crate) fn set_provider_enabled(id: &str, enabled: bool) -> anyhow::Result<()> {
    codex_mixin::application::provider::set_provider_enabled(id, enabled)?;
    after_provider_commit("imagegen skill sync", sync_imagegen_skill)?;
    println!(
        "provider {}: {id}",
        if enabled { "enabled" } else { "disabled" }
    );
    Ok(())
}

pub(crate) fn remove_provider(id: &str) -> anyhow::Result<()> {
    codex_mixin::application::provider::remove_provider(id)?;
    after_provider_commit("imagegen skill sync", sync_imagegen_skill)?;
    println!("provider removed: {id}");
    Ok(())
}

pub(crate) fn reorder_providers(ids: Vec<String>) -> anyhow::Result<()> {
    let order = ids.join(", ");
    codex_mixin::application::provider::reorder_providers(&ids)?;
    println!("provider order updated: {order}");
    Ok(())
}
