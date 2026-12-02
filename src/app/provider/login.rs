//! Explicit OAuth login owns credentials without rewriting other applications' auth.
use std::path::Path;

use anyhow::Context;

use crate::config::{PendingOAuthWrite, StoredGatewayConfig, mutate_stored_config_with_credential};
use crate::provider::{
    DefaultOpenAiAccount, LegacyDefaultAccount, OAuthCredentialSource, ProviderDefinition,
    ProviderOAuthBinding, ProviderPreset, allocate_default_provider_id, default_openai_instance,
};

/// Sign in with a browser and bind the resulting account to its instance.
///
/// The login runs entirely outside the configuration lock; only the validated
/// publication of the credentials and the provider binding is atomic, so a
/// rejected login never overwrites the credentials that are in use.
pub async fn authorize_add(
    preset: ProviderPreset,
    provider: Option<&ProviderDefinition>,
    draft: Option<(ProviderDefinition, Option<String>)>,
    timeout_seconds: u64,
    show_url: impl Fn(&str),
) -> anyhow::Result<()> {
    match preset {
        ProviderPreset::OpenAi => {
            authorize_openai(provider, draft, timeout_seconds, show_url).await
        }
        ProviderPreset::Agy => authorize_agy(provider, timeout_seconds, show_url).await,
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
    show_url: impl Fn(&str),
) -> anyhow::Result<()> {
    let provider = draft.as_ref().map(|(provider, _)| provider).or(provider);
    let path = match provider {
        Some(provider) => provider
            .oauth_credential_path()
            .context("provider has no owned OAuth path")?,
        None => crate::platform::oauth::oauth_path("official"),
    };
    anyhow::ensure!(
        path != crate::platform::oauth::codex_auth_path(),
        "the Codex CLI owns that login; sign in with the Codex CLI instead of authorizing it here"
    );
    let candidate =
        crate::provider::auth::oauth::login_candidate("official", timeout_seconds, show_url)
            .await?;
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
) -> anyhow::Result<String> {
    let index = match requested_id {
        Some(id) => config
            .providers
            .iter()
            .position(|provider| provider.id == id),
        None => config
            .providers
            .iter()
            .position(ProviderDefinition::is_default_account_binding),
    };
    if let Some((provider, _)) = draft.as_ref() {
        anyhow::ensure!(index.is_none(), "provider {} already exists", provider.id);
    }
    if let Some(index) = index {
        let provider = &config.providers[index];
        // Explicit default sign-in can obtain an independent login for the
        // same account without changing the Codex CLI credential.
        let replaces_external = requested_id.is_none()
            && provider
                .oauth
                .as_ref()
                .is_some_and(|binding| binding.source == OAuthCredentialSource::ExternalCodex);
        anyhow::ensure!(
            replaces_external
                || provider.oauth_credential_path().as_deref() == Some(credential_path),
            "provider {} changed while authorizing; retry",
            provider.id
        );
        anyhow::ensure!(
            !provider.oauth.as_ref().is_some_and(|binding| {
                account_id.is_some_and(|account_id| {
                    binding.account_id.is_some() && !binding.account_matches(account_id)
                })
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
            // instead of being served silently. An explicit default sign-in
            // binds the newly obtained credentials in Mixin's own file.
            let source = if requested_id.is_none() {
                OAuthCredentialSource::Main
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
        (Some(_), Some(_)) => anyhow::bail!("provider was added while authorizing"),
    };
    if config
        .providers
        .iter()
        .any(|provider| provider.id == provider_id && provider.is_default_account_binding())
    {
        // An explicit sign-in of the default account is the only way to clear
        // the removal tombstone.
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

/// Sign in an AGY instance and drop the directory of the previous account.
async fn authorize_agy(
    provider: Option<&ProviderDefinition>,
    timeout_seconds: u64,
    show_url: impl Fn(&str),
) -> anyhow::Result<()> {
    let path = match provider {
        Some(provider) => provider
            .owned_oauth_path()
            .context("provider has no owned OAuth path")?,
        None => crate::platform::oauth::oauth_path("agy"),
    };
    crate::provider::auth::oauth::login("agy", &path, timeout_seconds, show_url).await?;
    let provider_id = provider.map_or("agy", |provider| provider.id.as_str());
    if !crate::config::load_stored_config()?.is_some_and(|config| {
        config
            .providers
            .iter()
            .any(|provider| provider.id == provider_id)
    }) {
        return Ok(());
    }
    crate::config::mutate_stored_config(|config| {
        for provider in config.providers.iter_mut().filter(|provider| {
            provider.preset_id.as_deref() == Some("agy")
                && provider.auth.api_key.trim().is_empty()
                && provider.id == provider_id
        }) {
            provider.cached_models.clear();
            provider.models_refreshed_at_ms = None;
            provider.models_refresh_error =
                Some("AGY OAuth account changed; refresh the model directory".to_owned());
        }
        Ok(())
    })
    .map_err(|source| super::super::error::OperationError::AfterCommit {
        stage: "OAuth provider configuration",
        source,
    })?;
    Ok(())
}
