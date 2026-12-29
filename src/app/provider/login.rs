//! Explicit OAuth login owns credentials without rewriting other applications' auth.
use std::path::Path;
use std::time::Duration;

use anyhow::Context;

use crate::config::{
    CommitStepError, PendingOAuthWrite, StoredGatewayConfig, mutate_stored_config_and_then,
    mutate_stored_config_with_credential, mutate_stored_config_with_credential_and_then,
};
use crate::error::ErrorReason;
use crate::provider::{
    DefaultOpenAiAccount, LegacyDefaultAccount, OAuthCredentialSource, ProviderDefinition,
    ProviderOAuthBinding, ProviderPreset, allocate_default_provider_id, default_openai_instance,
};

/// Sign in with the preset's OAuth flow and bind the resulting account.
///
/// Login runs outside the configuration lock. File-backed accounts publish
/// the validated credential and provider binding in a single transaction.
pub async fn authorize_add(
    preset: ProviderPreset,
    provider: Option<&ProviderDefinition>,
    draft: Option<(ProviderDefinition, Option<String>)>,
    timeout_seconds: u64,
    device_code: bool,
    show_url: impl Fn(&str),
    show_device: impl Fn(&str, &str),
) -> anyhow::Result<()> {
    anyhow::ensure!(
        (1..=600).contains(&timeout_seconds),
        "OAuth timeout must be between 1 and 600 seconds"
    );
    match preset {
        ProviderPreset::OpenAi => {
            authorize_openai(
                provider,
                draft,
                timeout_seconds,
                device_code,
                show_url,
                show_device,
            )
            .await
        }
        ProviderPreset::ClaudeCode => {
            authorize_claude_code(
                provider,
                draft,
                Duration::from_secs(timeout_seconds),
                show_url,
            )
            .await
        }
        ProviderPreset::Agy
        | ProviderPreset::ChatGptApi
        | ProviderPreset::GeminiCli
        | ProviderPreset::Copilot => {
            authorize_owned_account(
                preset,
                provider,
                draft,
                timeout_seconds,
                show_url,
                show_device,
            )
            .await
        }
        _ => anyhow::bail!("this provider preset does not use browser OAuth"),
    }
}

/// Authorize the default ChatGPT account or a named instance.
///
/// A draft is inserted in the same transaction as its credential. An explicit
/// default login saves Mixin's own credentials for the bound account.
async fn authorize_openai(
    provider: Option<&ProviderDefinition>,
    draft: Option<(ProviderDefinition, Option<String>)>,
    timeout_seconds: u64,
    device_code: bool,
    show_url: impl Fn(&str),
    show_device: impl Fn(&str, &str),
) -> anyhow::Result<()> {
    let provider = draft.as_ref().map(|(provider, _)| provider).or(provider);
    let has_other_main = crate::config::effective_stored_config()
        .ok()
        .is_some_and(|config| {
            config.providers.iter().any(|existing| {
                provider.is_none_or(|target| existing.id != target.id)
                    && existing
                        .oauth
                        .as_ref()
                        .is_some_and(|binding| binding.source == OAuthCredentialSource::Main)
            })
        });
    let is_primary_target = match provider {
        None => !has_other_main,
        Some(provider) => {
            draft.is_none()
                && !has_other_main
                && super::default_account_provider()
                    .ok()
                    .flatten()
                    .is_some_and(|primary| {
                        primary.id == provider.id && primary.is_default_account_binding()
                    })
        }
    };
    let path = if is_primary_target {
        crate::platform::oauth::oauth_path("official")
    } else {
        let provider = provider.context("missing OpenAI provider")?;
        if provider
            .oauth
            .as_ref()
            .is_some_and(|binding| binding.source == OAuthCredentialSource::ExternalCodex)
        {
            // Upgrading an offline external Codex provider creates an
            // independent Mixin-owned account login without touching Codex.
            crate::platform::oauth::account_oauth_path(&provider.id)
        } else {
            provider
                .oauth_credential_path()
                .context("provider has no owned OAuth path")?
        }
    };
    anyhow::ensure!(
        path != crate::platform::oauth::codex_auth_path(),
        "the Codex CLI owns that login; sign in with the Codex CLI instead of authorizing it here"
    );
    let candidate = if device_code {
        crate::provider::auth::oauth::login_openai_device(
            Duration::from_secs(timeout_seconds),
            show_device,
        )
        .await?
    } else {
        crate::provider::auth::oauth::login_candidate("official", timeout_seconds, show_url).await?
    };
    let account_id = candidate.account_id().map(str::to_owned);
    let bytes = candidate.bytes()?;
    let provider_id = provider.map(|provider| provider.id.clone());
    // The identity is re-validated against the configuration read inside the
    // write lock, so a concurrent edit cannot slip a duplicate or a swapped
    // account past it.
    let provider_id = tokio::task::spawn_blocking(move || {
        mutate_stored_config_with_credential(
            PendingOAuthWrite {
                path: path.clone(),
                bytes,
            },
            |config| {
                bind_openai_account(
                    config,
                    provider_id.as_deref(),
                    draft,
                    &path,
                    account_id.as_deref(),
                    is_primary_target,
                )
            },
        )
    })
    .await
    .context("join OAuth credential commit")?
    .map_err(|source| super::super::error::OperationError::BeforeCommit { source })?;
    tracing::info!(provider = %provider_id, "ChatGPT account authorized");
    super::invalidate_provider_caches()?;
    Ok(())
}

/// Publish a confirmed account and return the instance that now holds it.
///
/// Every check runs against the configuration read inside the write lock, so a
/// concurrent edit cannot slip a duplicate or a swapped account past it.
fn bind_openai_account(
    config: &mut StoredGatewayConfig,
    requested_id: Option<&str>,
    draft: Option<(ProviderDefinition, Option<String>)>,
    credential_path: &Path,
    account_id: Option<&str>,
    default_account: bool,
) -> anyhow::Result<String> {
    let index = match requested_id {
        Some(id) => config
            .providers
            .iter()
            .position(|provider| provider.id == id),
        None => config
            .default_openai_account
            .as_ref()
            .and_then(DefaultOpenAiAccount::instance_id)
            .and_then(|id| {
                config
                    .providers
                    .iter()
                    .position(|provider| provider.id == id)
            })
            .or_else(|| {
                config.providers.iter().position(|provider| {
                    provider
                        .oauth
                        .as_ref()
                        .is_some_and(|binding| binding.source == OAuthCredentialSource::Main)
                })
            }),
    };
    if let Some((provider, _)) = draft.as_ref() {
        anyhow::ensure!(index.is_none(), "provider {} already exists", provider.id);
    }
    if let Some(index) = index {
        let provider = &config.providers[index];
        anyhow::ensure!(
            provider.preset_id.as_deref() == Some(ProviderPreset::OpenAi.as_str()),
            ErrorReason::ChangedElsewhere.error(format!(
                "provider {} changed while authorizing; retry",
                provider.id
            ))
        );
        // Explicit sign-in can upgrade an ExternalCodex provider to a
        // Mixin-owned credential (Main for the active primary, Account for an
        // offline external entry) without changing Codex's auth file.
        let replaces_external = provider
            .oauth
            .as_ref()
            .is_some_and(|binding| binding.source == OAuthCredentialSource::ExternalCodex);
        anyhow::ensure!(
            replaces_external
                || provider.oauth_credential_path().as_deref() == Some(credential_path),
            ErrorReason::ChangedElsewhere.error(format!(
                "provider {} changed while authorizing; retry",
                provider.id
            ))
        );
        anyhow::ensure!(
            !provider.oauth.as_ref().is_some_and(|binding| {
                binding.account_id.is_some()
                    && account_id.is_none_or(|account_id| !binding.account_matches(account_id))
            }),
            "provider {} is bound to a different ChatGPT account; sign into that account again, or add the new account under another provider ID",
            provider.id
        );
    }
    for (other_index, other) in config.providers.iter().enumerate() {
        if Some(other_index) == index {
            continue;
        }
        if let Some(account_id) = account_id {
            anyhow::ensure!(
                !holds_account(other, account_id)?,
                "this ChatGPT account is already configured; sign into a different account, for example in a private browser window"
            );
        }
    }
    let provider_id = match (index, draft) {
        (Some(index), None) => {
            let provider = &mut config.providers[index];
            // An explicit sign-in confirms who owns the login: pin that identity
            // on the instance, so a later login swap is detected as a change
            // instead of being served silently.
            let source = if default_account {
                OAuthCredentialSource::Main
            } else if provider
                .oauth
                .as_ref()
                .is_some_and(|binding| binding.source == OAuthCredentialSource::ExternalCodex)
            {
                OAuthCredentialSource::Account
            } else {
                provider
                    .oauth
                    .as_ref()
                    .map_or(OAuthCredentialSource::Account, |binding| binding.source)
            };
            provider.oauth = Some(ProviderOAuthBinding::new(
                source,
                account_id.map(str::to_owned),
            ));
            provider.id.clone()
        }
        (None, Some((mut provider, gateway_api_key))) => {
            let provider_id = provider.id.clone();
            provider.oauth = Some(ProviderOAuthBinding::new(
                OAuthCredentialSource::Account,
                account_id.map(str::to_owned),
            ));
            super::add_provider_config(config, provider, gateway_api_key)?;
            provider_id
        }
        (None, None) => {
            anyhow::ensure!(
                requested_id.is_none(),
                "the provider was removed while authorizing; add it again"
            );
            let provider_id =
                allocate_default_provider_id(config.providers.iter().map(|p| p.id.as_str()));
            let legacy = LegacyDefaultAccount {
                source: OAuthCredentialSource::Main,
                account_id: account_id.map(str::to_owned),
            };
            config.providers.push(default_openai_instance(
                &provider_id,
                &legacy,
                config.official_selected_models.clone(),
                &config.official_model_order,
                &config.official_model_contexts,
            ));
            provider_id
        }
        (Some(_), Some(_)) => anyhow::bail!(
            ErrorReason::ChangedElsewhere.error("provider was added while authorizing")
        ),
    };
    let matches_codex_active = account_id.is_some()
        && crate::provider::current_external_codex_account_id().as_deref() == account_id;
    let clears_suppression = config
        .default_openai_account
        .as_ref()
        .is_some_and(|mapping| mapping.is_suppressed_for(account_id));
    if default_account || matches_codex_active || clears_suppression {
        config.default_openai_account = Some(DefaultOpenAiAccount::new(&provider_id));
    }
    Ok(provider_id)
}

/// Whether another instance already serves `account_id`.
///
/// The recorded binding counts even while its file is unreadable: a second
/// instance for the same account must be rejected before any write, and the
/// pinned identity is the authoritative record of who owns the login.
fn holds_account(provider: &ProviderDefinition, account_id: &str) -> anyhow::Result<bool> {
    if provider.preset_id.as_deref() != Some(ProviderPreset::OpenAi.as_str()) {
        return Ok(false);
    }
    if provider
        .oauth
        .as_ref()
        .is_some_and(|binding| binding.account_matches(account_id))
    {
        return Ok(true);
    }
    let Some(path) = provider.oauth_credential_path() else {
        return Ok(false);
    };
    Ok(crate::provider::official_account_id_at(&path)?.as_deref() == Some(account_id))
}

/// Publish a provider and its OAuth credential atomically.
async fn authorize_owned_account(
    preset: ProviderPreset,
    existing: Option<&ProviderDefinition>,
    draft: Option<(ProviderDefinition, Option<String>)>,
    timeout_seconds: u64,
    show_url: impl Fn(&str),
    show_device: impl Fn(&str, &str),
) -> anyhow::Result<()> {
    use crate::provider::auth::{chatgpt_api, copilot, gemini_cli, oauth};

    let provider = draft
        .as_ref()
        .map(|(provider, _)| provider)
        .or(existing)
        .context("an OAuth provider instance is required")?;
    let path = provider
        .owned_oauth_path()
        .context("provider has no owned OAuth path")?;
    let timeout = Duration::from_secs(timeout_seconds);
    let bytes = match preset {
        ProviderPreset::Agy => oauth::login_candidate("agy", timeout_seconds, show_url)
            .await?
            .bytes()?,
        ProviderPreset::ChatGptApi => {
            let existing_client_id = chatgpt_api::existing_client_id(&path);
            let document = tokio::time::timeout(
                timeout,
                chatgpt_api::login_chatgpt_api(existing_client_id.as_deref(), timeout, show_url),
            )
            .await
            .context("ChatGPT API sign-in timed out")??;
            serde_json::to_vec(&document)?
        }
        ProviderPreset::GeminiCli => {
            let document =
                tokio::time::timeout(timeout, gemini_cli::login_gemini_cli(timeout, show_url))
                    .await
                    .context("Gemini CLI sign-in timed out")??;
            serde_json::to_vec(&document)?
        }
        ProviderPreset::Copilot => {
            serde_json::to_vec(&copilot::login_copilot_device(timeout, show_device).await?)?
        }
        _ => anyhow::bail!("this provider does not use a standalone OAuth credential"),
    };
    let existing = existing.cloned();
    let credential_path = path.clone();
    tokio::task::spawn_blocking(move || {
        mutate_stored_config_with_credential_and_then(
            PendingOAuthWrite {
                path: credential_path,
                bytes,
            },
            |config| finish_named_login(config, existing.as_ref(), draft),
            |()| crate::provider::local_oauth::set_preset_ignored(preset.as_str(), false),
        )
    })
    .await
    .context("join OAuth credential commit")?
    .map_err(|error| match error {
        CommitStepError::BeforeCommit(source) => {
            super::super::error::OperationError::BeforeCommit { source }
        }
        CommitStepError::AfterCommit(source) => super::super::error::OperationError::AfterCommit {
            stage: "discovered login ignore list",
            source,
        },
    })?;
    if preset == ProviderPreset::Agy {
        crate::provider::auth::agy::invalidate_agy_cache(&path).await;
    }
    super::invalidate_provider_caches()?;
    Ok(())
}

async fn authorize_claude_code(
    existing: Option<&ProviderDefinition>,
    draft: Option<(ProviderDefinition, Option<String>)>,
    timeout: Duration,
    show_url: impl Fn(&str),
) -> anyhow::Result<()> {
    let provider = draft
        .as_ref()
        .map(|(provider, _)| provider)
        .or(existing)
        .context("a Claude Code provider instance is required")?;
    crate::provider::auth::claude_code::login_claude_code(&provider.id, timeout, show_url).await?;
    mutate_stored_config_and_then(
        |config| finish_named_login(config, existing, draft),
        |()| {
            crate::provider::local_oauth::set_preset_ignored(
                ProviderPreset::ClaudeCode.as_str(),
                false,
            )
        },
    )
    .map_err(|error| match error {
        CommitStepError::BeforeCommit(source) => super::super::error::OperationError::AfterCommit {
            stage: "OAuth provider configuration",
            source,
        },
        CommitStepError::AfterCommit(source) => super::super::error::OperationError::AfterCommit {
            stage: "discovered login ignore list",
            source,
        },
    })?;
    super::invalidate_provider_caches()?;
    Ok(())
}

fn finish_named_login(
    config: &mut StoredGatewayConfig,
    existing: Option<&ProviderDefinition>,
    draft: Option<(ProviderDefinition, Option<String>)>,
) -> anyhow::Result<()> {
    if let Some((provider, gateway_api_key)) = draft {
        return super::add_provider_config(config, provider, gateway_api_key);
    }
    let snapshot = existing.context("missing existing provider")?;
    let provider = super::provider_mut(config, &snapshot.id)?;
    super::ensure_refresh_snapshot(provider, snapshot, &snapshot.id)?;
    anyhow::ensure!(
        provider.preset_id == snapshot.preset_id,
        ErrorReason::ChangedElsewhere.error(format!(
            "provider {} changed while authorizing; retry",
            snapshot.id
        ))
    );
    provider.auth.api_key.clear();
    provider.discovered_credential = None;
    provider.invalidate_account_catalog();
    Ok(())
}
