//! The pre-provider default ChatGPT account, projected as an ordinary provider.
//!
//! Before provider instances existed, the gateway backed one implicit account:
//! Mixin's own login (`oauth/official.json`) or the Codex CLI login. That
//! account is not a new account anymore; it becomes a normal `openai` provider
//! instance so the same instance drives login, outbound auth, model discovery
//! and quota.
//!
//! The mapping stored next to the configuration remembers which instance holds
//! the account, and whether the user removed it on purpose. It never stores the
//! account ID: the instance binding owns that, so there is a single source of
//! truth per fact.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::ModelOrder;
use super::local_oauth::PENDING_REFRESH;
use super::oauth_binding::{OAuthCredentialSource, ProviderOAuthBinding};
use super::spec::ProviderPreset;
use super::types::{ModelSelectionMode, ProviderDefinition, validate_provider_id};

/// Pin the account of a stored version 2 named OpenAI account, without touching
/// its cached models.
///
/// The login is read next to `config_path`, never from the process-wide config
/// location, so reading an alternate configuration or importing one cannot
/// adopt this machine's named accounts. An unreadable or invalid login leaves
/// the instance unbound.
pub fn backfill_named_openai_bindings(providers: &mut [ProviderDefinition], config_path: &Path) {
    for provider in providers.iter_mut() {
        if provider.preset_id.as_deref() != Some("openai") || provider.oauth.is_some() {
            continue;
        }
        if validate_provider_id(&provider.id).is_err() {
            continue;
        }
        let path = crate::platform::oauth::account_oauth_path_at(config_path, &provider.id);
        match super::auth::official::account_id_at(&path) {
            Ok(Some(account_id)) => {
                provider.oauth = Some(ProviderOAuthBinding::new(
                    OAuthCredentialSource::Account,
                    Some(account_id),
                ));
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(
                provider = %provider.id,
                error = %format!("{error:#}"),
                "legacy OpenAI login is unreadable; the account stays unbound"
            ),
        }
    }
}

/// Which provider instance owns the legacy default account, and whether the
/// user removed it.
///
/// `suppressed` is a tombstone: a removed default account must not come back
/// when a Mixin login or a Codex CLI login is still present on disk. Only an
/// explicit add of the default account clears it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DefaultOpenAiAccount {
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suppressed: bool,
}

impl DefaultOpenAiAccount {
    pub fn new(provider_id: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            suppressed: false,
        }
    }

    pub fn is_suppressed(&self) -> bool {
        self.suppressed
    }

    /// Instance ID this mapping points at, unless the account was removed.
    pub fn instance_id(&self) -> Option<&str> {
        (!self.suppressed).then_some(self.provider_id.as_str())
    }

    /// Remember the instance that now holds the default account.
    pub fn bind(&mut self, provider_id: impl Into<String>) {
        self.provider_id = provider_id.into();
        self.suppressed = false;
    }

    /// Tombstone the mapping after the user removed the default account.
    pub fn suppress(&mut self) {
        self.suppressed = true;
    }
}

/// The legacy default login found on disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LegacyDefaultAccount {
    pub source: OAuthCredentialSource,
    pub account_id: Option<String>,
}

/// Inspect the pre-provider default login without writing anything.
///
/// The order matches the legacy lookup: Mixin's own login first, then the Codex
/// CLI login (file, or its macOS Keychain entry when the file is absent). A
/// present but unreadable login still reports its source, so the instance can
/// ask for re-authorization instead of silently disappearing or switching
/// accounts.
pub fn inspect_legacy_default_account(config_path: &Path) -> Option<LegacyDefaultAccount> {
    inspect_legacy_main_account(config_path).or_else(inspect_legacy_external_codex)
}

/// Inspect only Mixin's own login, which lives next to `config_path`.
///
/// Reading the Codex CLI login instead reaches outside the configuration's own
/// directory, so callers use this when they must not depend on the host's HOME.
pub fn inspect_legacy_main_account(config_path: &Path) -> Option<LegacyDefaultAccount> {
    let main = crate::platform::oauth::oauth_path_at(config_path, "official");
    if main.is_file() {
        let account_id = match super::auth::official::account_id_at(&main) {
            Ok(account_id) => account_id,
            Err(error) => {
                tracing::warn!(
                    path = %main.display(),
                    error = %format!("{error:#}"),
                    "existing OpenAI login is unreadable; the default account needs re-authorization"
                );
                None
            }
        };
        return Some(LegacyDefaultAccount {
            source: OAuthCredentialSource::Main,
            account_id,
        });
    }
    None
}

/// Inspect the Codex CLI login (file, or its macOS Keychain entry).
fn inspect_legacy_external_codex() -> Option<LegacyDefaultAccount> {
    let external = crate::platform::oauth::codex_auth_path();
    match super::auth::official::account_id_at(&external) {
        Ok(Some(account_id)) => Some(LegacyDefaultAccount {
            source: OAuthCredentialSource::ExternalCodex,
            account_id: Some(account_id),
        }),
        // A Codex config that only carries `OPENAI_API_KEY` is not a ChatGPT
        // login, so it never becomes the default account.
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(
                path = %external.display(),
                error = %format!("{error:#}"),
                "local Codex login is unreadable; the default account needs re-authorization"
            );
            external.is_file().then_some(LegacyDefaultAccount {
                source: OAuthCredentialSource::ExternalCodex,
                account_id: None,
            })
        }
    }
}

/// Allocate the instance ID for the migrated default account.
///
/// `openai` is preferred; an existing user instance keeps that name, so the
/// account moves to `openai-codex` and then a numbered suffix.
pub fn allocate_default_provider_id<'a>(existing: impl IntoIterator<Item = &'a str>) -> String {
    let existing: std::collections::HashSet<&str> = existing.into_iter().collect();
    if !existing.contains("openai") {
        return "openai".to_owned();
    }
    let mut index = 0u32;
    loop {
        let candidate = match index {
            0 => "openai-codex".to_owned(),
            _ => format!("openai-codex-{}", index.saturating_add(1)),
        };
        if !existing.contains(candidate.as_str()) {
            return candidate;
        }
        index = index.saturating_add(1);
    }
}

/// Build the provider instance for the legacy default account.
///
/// The explicit model selection mode preserves the old distinction: an unset
/// `official_selected_models` means "no restriction" (`All`), while an explicit
/// list - including an empty one - means exactly those models.
pub fn default_openai_instance(
    provider_id: &str,
    legacy: &LegacyDefaultAccount,
    selected_models: Option<Vec<String>>,
    model_order: &ModelOrder,
    model_context_overrides: &BTreeMap<String, u64>,
) -> ProviderDefinition {
    let mut provider = ProviderPreset::OpenAi.create(provider_id, "");
    provider.model_order = *model_order;
    provider.model_context_overrides = model_context_overrides.clone();
    match selected_models {
        Some(mut models) => {
            model_order.apply(&mut models);
            provider.selected_models = models;
            provider.model_selection = ModelSelectionMode::Selected;
        }
        None => {
            provider.selected_models = Vec::new();
            provider.model_selection = ModelSelectionMode::All;
        }
    }
    provider.oauth = Some(ProviderOAuthBinding::new(
        legacy.source,
        legacy.account_id.clone(),
    ));
    provider.cached_models.clear();
    provider.models_refreshed_at_ms = None;
    provider.models_refresh_error = Some(PENDING_REFRESH.to_owned());
    provider.enabled = true;
    provider
}

/// Check that the stored mapping and the provider instances agree.
///
/// The same invariant guards reads, the projection and every explicit save, so
/// a configuration that lost the instance, points at the wrong one or keeps an
/// instance the user removed is refused instead of being silently repaired.
pub fn validate_default_openai_account(
    providers: &[ProviderDefinition],
    mapping: Option<&DefaultOpenAiAccount>,
) -> anyhow::Result<()> {
    let mut bound = providers
        .iter()
        .filter(|provider| provider.is_default_account_binding());
    if let (Some(first), Some(second)) = (bound.next(), bound.next()) {
        anyhow::bail!(
            "providers {} and {} are both bound to the default ChatGPT account; only one instance may hold it",
            first.id,
            second.id
        );
    }
    let bound = providers
        .iter()
        .find(|provider| provider.is_default_account_binding());
    match mapping {
        Some(mapping) if mapping.is_suppressed() => {
            if let Some(provider) = bound {
                anyhow::bail!(
                    "provider configuration says the default ChatGPT account was removed, but provider {} is still bound to it; remove the instance or restore the mapping",
                    provider.id
                );
            }
        }
        Some(mapping) => match bound {
            Some(provider) if provider.id == mapping.provider_id => {}
            Some(provider) => anyhow::bail!(
                "provider configuration records provider {} as the default ChatGPT account, but provider {} is bound to it; restore the configuration file",
                mapping.provider_id,
                provider.id
            ),
            None => anyhow::bail!(
                "provider configuration records provider {} as the default ChatGPT account, but no instance with that ID is bound to it; restore the configuration or re-add the account",
                mapping.provider_id
            ),
        },
        None => {
            if let Some(provider) = bound {
                anyhow::bail!(
                    "provider {} is bound to the legacy ChatGPT account but the configuration has no default account mapping; restore the configuration file",
                    provider.id
                );
            }
        }
    }
    Ok(())
}

/// Project the legacy default account into the provider list, in memory only.
///
/// Returns the mapping to store when the projection added an instance. Nothing
/// is persisted here: the caller decides whether this read also commits (first
/// explicit write) or stays read-only (`providers list`, startup probes).
pub fn project_default_openai_account(
    providers: &mut Vec<ProviderDefinition>,
    mapping: Option<&DefaultOpenAiAccount>,
    selected_models: Option<Vec<String>>,
    model_order: &ModelOrder,
    model_context_overrides: &BTreeMap<String, u64>,
    config_path: &Path,
    include_external_codex: bool,
) -> anyhow::Result<Option<DefaultOpenAiAccount>> {
    validate_default_openai_account(providers, mapping)?;
    if mapping.is_some() {
        // The mapping and the instance already agree; a read must not look at
        // any login again, and a removed account stays removed.
        return Ok(None);
    }
    // Never bound before: project a read-only instance from the login that is
    // on disk. Nothing is written until the user acts.
    let legacy = if include_external_codex {
        inspect_legacy_default_account(config_path)
    } else {
        inspect_legacy_main_account(config_path)
    };
    let Some(legacy) = legacy else {
        return Ok(None);
    };
    let provider_id = allocate_default_provider_id(providers.iter().map(|p| p.id.as_str()));
    providers.push(default_openai_instance(
        &provider_id,
        &legacy,
        selected_models,
        model_order,
        model_context_overrides,
    ));
    Ok(Some(DefaultOpenAiAccount::new(provider_id)))
}
