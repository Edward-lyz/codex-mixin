use anyhow::Context;
use std::collections::{HashMap, HashSet};

use crate::config::{
    CommitStepError, StoredGatewayConfig, mutate_stored_config, mutate_stored_config_and_then,
};
use crate::provider::capabilities::ProviderCapabilities;
use crate::provider::{
    DefaultOpenAiAccount, ModelDiscoveryChanges, ProviderDefinition, ProviderModel, ProviderPreset,
    ProviderProtocol, ProviderQuotaParser, apply_discovered_models, catalog_model_slug,
};
use crate::web_search::WebSearchCapabilities;

use super::error::OperationError;

pub mod build;
pub mod discovery;
pub mod login;
pub mod models;
pub mod skill;

pub fn required(label: &str, value: String) -> anyhow::Result<String> {
    let value = value.trim().to_owned();
    anyhow::ensure!(!value.is_empty(), "{label} cannot be empty");
    Ok(value)
}

pub fn normalize_base_url(value: String) -> anyhow::Result<String> {
    let mut value = required("base URL", value)?;
    while value.ends_with('/') {
        value.pop();
    }
    anyhow::ensure!(
        value.starts_with("http://") || value.starts_with("https://"),
        "base URL must start with http:// or https://"
    );
    Ok(value)
}

pub fn commit_provider_change<T>(
    mutation: impl FnOnce(&mut StoredGatewayConfig) -> anyhow::Result<T>,
) -> Result<T, OperationError> {
    mutate_stored_config(mutation).map_err(|source| OperationError::BeforeCommit { source })
}

pub fn after_provider_commit<T>(
    stage: &'static str,
    action: impl FnOnce() -> anyhow::Result<T>,
) -> Result<T, OperationError> {
    action().map_err(|source| OperationError::AfterCommit { stage, source })
}

pub async fn after_provider_commit_async<T>(
    stage: &'static str,
    action: impl std::future::Future<Output = anyhow::Result<T>>,
) -> Result<T, OperationError> {
    action
        .await
        .map_err(|source| OperationError::AfterCommit { stage, source })
}

#[derive(Debug, Eq, PartialEq)]
pub struct RemovedProvider {
    pub renames: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct DiscoveredQuota {
    pub url: String,
    pub parser: ProviderQuotaParser,
    pub currency: Option<String>,
}

pub fn provider_for_refresh(id: &str) -> anyhow::Result<ProviderDefinition> {
    let config = crate::config::load_stored_config()?
        .ok_or_else(|| anyhow::anyhow!("provider configuration is missing"))?;
    config
        .providers
        .into_iter()
        .find(|provider| provider.id == id)
        .ok_or_else(|| anyhow::anyhow!("unknown provider: {id}"))
}

pub fn record_refresh_failure(
    id: &str,
    snapshot: &ProviderDefinition,
    stored_error: String,
    quota: Option<&DiscoveredQuota>,
) -> anyhow::Result<()> {
    mutate_stored_config(|config| {
        let current = provider_mut(config, id)?;
        ensure_refresh_snapshot(current, snapshot, id)?;
        current.models_refresh_error = Some(stored_error);
        if let Some(quota) = quota {
            apply_quota(current, quota);
        }
        Ok(())
    })?;
    WebSearchCapabilities::clear_default_cache()?;
    Ok(())
}

pub fn commit_discovered_models(
    id: &str,
    snapshot: &ProviderDefinition,
    models: Vec<ProviderModel>,
    quota: Option<&DiscoveredQuota>,
) -> anyhow::Result<ModelDiscoveryChanges> {
    let (changes, search_capabilities_changed) = mutate_stored_config(|config| {
        let (changes, search_capabilities_changed) = {
            let current = provider_mut(config, id)?;
            ensure_refresh_snapshot(current, snapshot, id)?;
            let previous_web_search = current
                .cached_models
                .iter()
                .map(|model| (model.id.clone(), model.supports_web_search))
                .collect::<std::collections::HashMap<_, _>>();
            if let Some(quota) = quota {
                apply_quota(current, quota);
            }
            let changes = apply_discovered_models(current, models)?;
            let search_capabilities_changed = !changes.added.is_empty()
                || !changes.removed.is_empty()
                || current.cached_models.iter().any(|model| {
                    previous_web_search.get(&model.id) != Some(&model.supports_web_search)
                });
            (changes, search_capabilities_changed)
        };
        // Commit the provider catalog and disable affected routes in the same
        // write, so a successful discovery never leaves an unsavable config.
        super::routing::disable_unavailable_routes(config)?;
        Ok((changes, search_capabilities_changed))
    })?;
    if search_capabilities_changed {
        WebSearchCapabilities::clear_default_cache()?;
    }
    Ok(changes)
}

pub fn commit_detected_endpoint(
    id: &str,
    snapshot: &ProviderDefinition,
    base_url: String,
    protocol: ProviderProtocol,
    api_path: String,
    models_path: String,
) -> Result<(), OperationError> {
    mutate_stored_config(|config| {
        apply_detected_endpoint(
            config,
            id,
            snapshot,
            base_url,
            protocol,
            api_path,
            models_path,
        )
    })
    .map_err(|source| OperationError::AfterCommit {
        stage: "detected protocol persistence",
        source,
    })?;
    invalidate_provider_caches()
}

#[allow(clippy::too_many_arguments)]
fn apply_detected_endpoint(
    config: &mut StoredGatewayConfig,
    id: &str,
    snapshot: &ProviderDefinition,
    base_url: String,
    protocol: ProviderProtocol,
    api_path: String,
    models_path: String,
) -> anyhow::Result<()> {
    let current = provider_mut(config, id)?;
    anyhow::ensure!(
        current == snapshot,
        "provider {id} changed during protocol detection; retry"
    );
    current.base_url = base_url;
    current.protocol = protocol;
    current.api_path = api_path;
    current.model_source =
        crate::provider::ProviderModelSource::OpenAiCompatible { path: models_path };
    current.validate()
}

fn ensure_refresh_snapshot(
    current: &ProviderDefinition,
    snapshot: &ProviderDefinition,
    id: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        current.base_url == snapshot.base_url
            && current.model_source == snapshot.model_source
            && current.auth == snapshot.auth
            && current.oauth == snapshot.oauth,
        "provider {id} discovery settings changed during refresh; retry"
    );
    Ok(())
}

fn apply_quota(provider: &mut ProviderDefinition, quota: &DiscoveredQuota) {
    provider.quota_url = Some(quota.url.clone());
    provider.quota_parser = quota.parser;
    provider.quota_currency.clone_from(&quota.currency);
}

pub fn set_provider_enabled(id: &str, enabled: bool) -> Result<(), OperationError> {
    commit_provider_change(|config| {
        require_providers(config)?;
        let id = resolved_provider_id(config, id)?;
        provider_mut(config, &id)?.enabled = enabled;
        Ok(())
    })?;
    invalidate_provider_caches()
}

pub fn add_provider(
    provider: ProviderDefinition,
    gateway_api_key: Option<String>,
) -> Result<(), OperationError> {
    let preset_id = provider.preset_id.clone();
    mutate_stored_config_and_then(
        |config| add_provider_config(config, provider, gateway_api_key),
        |()| {
            if let Some(preset_id) = preset_id.as_deref() {
                // An explicit add overrides an earlier removal of the discovered login
                // while still serialized under the configuration write lock.
                crate::provider::local_oauth::set_preset_ignored(preset_id, false)?;
            }
            Ok(())
        },
    )
    .map_err(|error| match error {
        CommitStepError::BeforeCommit(source) => OperationError::BeforeCommit { source },
        CommitStepError::AfterCommit(source) => OperationError::AfterCommit {
            stage: "discovered login ignore list",
            source,
        },
    })?;
    invalidate_provider_caches()
}

/// The providers the gateway would serve: stored ones minus auto-discovered
/// accounts whose login vanished, plus logins not saved yet. Read-only.
pub fn runtime_providers(
    stored: Vec<ProviderDefinition>,
) -> anyhow::Result<Vec<ProviderDefinition>> {
    crate::provider::local_oauth::runtime_providers(stored)
}

/// Whether a usable login for the selected AGY preset already exists.
pub fn local_agy_login_available(preset: ProviderPreset) -> bool {
    crate::provider::local_oauth::inspect(
        preset,
        &crate::provider::local_oauth::Locations::current(),
    )
    .is_some()
}

/// Saves AGY/Kiro logins found on this machine as ordinary providers and
/// resets the model directory of one whose account changed. Reading the
/// external credentials is all that happens here; nothing is sent upstream.
/// Returns the ids that were added or reset.
pub fn adopt_local_logins() -> anyhow::Result<Vec<String>> {
    // Dry run on a copy so an unchanged machine never rewrites the config.
    let mut preview = crate::config::load_stored_config()?
        .unwrap_or_default()
        .providers;
    if !crate::provider::local_oauth::reconcile(&mut preview)? {
        return Ok(Vec::new());
    }
    let touched = mutate_stored_config(|config| {
        let before: HashMap<String, Option<String>> = config
            .providers
            .iter()
            .map(|provider| (provider.id.clone(), provider.discovered_credential.clone()))
            .collect();
        crate::provider::local_oauth::reconcile(&mut config.providers)?;
        Ok(config
            .providers
            .iter()
            .filter(|provider| before.get(&provider.id) != Some(&provider.discovered_credential))
            .map(|provider| provider.id.clone())
            .collect::<Vec<_>>())
    })?;
    if !touched.is_empty() {
        WebSearchCapabilities::clear_default_cache()?;
        ProviderCapabilities::clear_default_cache()?;
    }
    Ok(touched)
}

pub fn add_provider_config(
    config: &mut StoredGatewayConfig,
    provider: ProviderDefinition,
    gateway_api_key: Option<String>,
) -> anyhow::Result<()> {
    let id = &provider.id;
    anyhow::ensure!(
        !config.providers.iter().any(|provider| &provider.id == id),
        "provider already exists: {id}"
    );
    if gateway_api_key.is_some() {
        config.gateway_api_key = gateway_api_key;
    }
    if provider.auxiliary_model_upstream {
        for existing in &mut config.providers {
            existing.auxiliary_model_upstream = false;
        }
    }
    config.providers.push(provider);
    Ok(())
}

pub fn update_provider(
    id: &str,
    snapshot: &ProviderDefinition,
    provider: ProviderDefinition,
    auxiliary_model_upstream: Option<bool>,
) -> Result<(), OperationError> {
    commit_provider_change(|config| {
        update_provider_config(config, id, snapshot, provider, auxiliary_model_upstream)
    })?;
    invalidate_provider_caches()
}

pub fn update_provider_config(
    config: &mut StoredGatewayConfig,
    id: &str,
    snapshot: &ProviderDefinition,
    provider: ProviderDefinition,
    auxiliary_model_upstream: Option<bool>,
) -> anyhow::Result<()> {
    require_providers(config)?;
    let current = provider_mut(config, id)?;
    anyhow::ensure!(
        current == snapshot,
        "provider {id} changed during update; retry"
    );
    let maps_titles = provider.codex_thread_title_model.is_some();
    let overrides_review = provider.auto_review_model.is_some();
    *current = provider;
    for other in &mut config.providers {
        if other.id != id {
            if maps_titles {
                other.codex_thread_title_model = None;
            }
            if overrides_review {
                other.auto_review_model = None;
            }
        }
    }
    if let Some(enabled) = auxiliary_model_upstream {
        set_auxiliary_upstream(config, id, enabled)?;
    }
    Ok(())
}

pub fn reorder_providers(ids: &[String]) -> Result<(), OperationError> {
    commit_provider_change(|config| reorder_provider_config(config, ids))?;
    invalidate_web_search_cache()
}

pub fn remove_provider(id: &str) -> Result<RemovedProvider, OperationError> {
    let mut owned_oauth_path = None;
    let mut owned_claude_profile_path = None;
    let (renames, _) = mutate_stored_config_and_then(
        |config| {
            let resolved = resolved_provider_id(config, id).ok();
            let Some(id) = resolved else {
                if let Some(preset_id) = unsaved_discovered_preset(id) {
                    return Ok((Vec::new(), Some(preset_id)));
                }
                require_providers(config)?;
                return Err(anyhow::anyhow!("unknown provider: {id}"));
            };
            require_providers(config)?;
            owned_oauth_path = config
                .providers
                .iter()
                .find(|provider| provider.id == id)
                .and_then(|provider| {
                    if provider.preset_id.as_deref() == Some(crate::provider::CLAUDE_CODE_PRESET_ID)
                    {
                        // A named provider owns its profile for as long as it
                        // exists. Clearing its token first must not orphan that
                        // profile; the default provider keeps the user's profile.
                        if crate::provider::claude_code::uses_isolated_profile(&provider.id) {
                            owned_claude_profile_path =
                                Some(crate::platform::oauth::claude_code_account_config_dir(
                                    &provider.id,
                                ));
                        }
                        (provider.id != crate::provider::CLAUDE_CODE_PRESET_ID)
                            .then(|| crate::provider::claude_code::limits_path(&provider.id))
                    } else if provider.is_legacy_oauth_instance()
                        && matches!(provider.preset_id.as_deref(), Some("agy" | "kiro"))
                    {
                        None
                    } else {
                        provider.owned_oauth_path()
                    }
                });
            let discovered_preset = config
                .providers
                .iter()
                .find(|provider| {
                    provider.id == id
                        && (provider.discovered_credential.is_some()
                            || provider
                                .preset_id
                                .as_deref()
                                .and_then(|preset_id| ProviderPreset::parse(preset_id).ok())
                                .is_some_and(|preset| {
                                    crate::provider::local_oauth::is_auto_preset(preset)
                                        && provider.id == preset.default_id()
                                }))
                })
                .and_then(|provider| provider.preset_id.clone());
            let renames = remove_provider_config(config, &id)?;
            Ok((renames, discovered_preset))
        },
        |(_, discovered_preset)| {
            if let Some(preset_id) = discovered_preset.as_deref() {
                // Persist the ignore marker only after validation and save
                // succeed, while still holding the configuration write lock so
                // concurrent adoption or adds cannot race with removal.
                crate::provider::local_oauth::set_preset_ignored(preset_id, true)?;
            }
            Ok(())
        },
    )
    .map_err(|error| match error {
        CommitStepError::BeforeCommit(source) => OperationError::BeforeCommit { source },
        CommitStepError::AfterCommit(source) => OperationError::AfterCommit {
            stage: "discovered login ignore list",
            source,
        },
    })?;
    if let Some(path) = owned_oauth_path {
        after_provider_commit("OAuth credential removal", || {
            for file in [&path, &path.with_extension("lock")] {
                match std::fs::remove_file(file) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error).context("remove owned OAuth credential file"),
                }
            }
            Ok(())
        })?;
    }
    if let Some(path) = owned_claude_profile_path {
        after_provider_commit(
            "Claude Code profile removal",
            || match std::fs::remove_dir_all(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).context("remove owned Claude Code account profile"),
            },
        )?;
    }
    invalidate_provider_caches()?;
    Ok(RemovedProvider { renames })
}

fn unsaved_discovered_preset(id: &str) -> Option<String> {
    let preset = ProviderPreset::parse(id).ok()?;
    if !crate::provider::local_oauth::is_auto_preset(preset)
        || id != preset.default_id()
        || crate::provider::local_oauth::is_preset_ignored(preset.as_str())
    {
        return None;
    }
    crate::provider::local_oauth::inspect(
        preset,
        &crate::provider::local_oauth::Locations::current(),
    )
    .map(|_| preset.as_str().to_owned())
}

pub fn set_auxiliary_upstream(
    config: &mut StoredGatewayConfig,
    id: &str,
    enabled: bool,
) -> anyhow::Result<()> {
    require_providers(config)?;
    let selected = config
        .providers
        .iter()
        .position(|provider| provider.id == id)
        .ok_or_else(|| anyhow::anyhow!("unknown provider: {id}"))?;
    if enabled {
        for provider in &mut config.providers {
            provider.auxiliary_model_upstream = false;
        }
    }
    config.providers[selected].auxiliary_model_upstream = enabled;
    Ok(())
}

fn invalidate_web_search_cache() -> Result<(), OperationError> {
    after_provider_commit("web search capability cache invalidation", || {
        WebSearchCapabilities::clear_default_cache().map(|_| ())
    })
}

fn invalidate_provider_caches() -> Result<(), OperationError> {
    invalidate_web_search_cache()?;
    after_provider_commit("provider capability cache invalidation", || {
        ProviderCapabilities::clear_default_cache().map(|_| ())
    })
}

fn require_providers(config: &StoredGatewayConfig) -> anyhow::Result<()> {
    anyhow::ensure!(
        !config.providers.is_empty(),
        "provider configuration is missing"
    );
    Ok(())
}

fn provider_mut<'a>(
    config: &'a mut StoredGatewayConfig,
    id: &str,
) -> anyhow::Result<&'a mut crate::provider::ProviderDefinition> {
    config
        .providers
        .iter_mut()
        .find(|provider| provider.id == id)
        .ok_or_else(|| anyhow::anyhow!("unknown provider: {id}"))
}

/// The published name of the default ChatGPT account in the version 1 CLI.
///
/// It is not a provider ID any more: the account is an ordinary `openai` preset
/// instance, and this alias resolves through the persisted mapping.
pub const DEFAULT_ACCOUNT_PROVIDER_ID: &str = "official";

/// The stored provider an operator-supplied provider ID refers to.
///
/// An exact provider ID always wins, so a user instance that happens to be
/// named `openai` is never mistaken for the default ChatGPT account. The legacy
/// `official` alias resolves only through the recorded default-account instance,
/// falling back to the credential binding for a configuration that has not been
/// written since the account was projected.
pub fn resolve_provider_id(config: &StoredGatewayConfig, id: &str) -> Option<String> {
    if config.providers.iter().any(|provider| provider.id == id) {
        return Some(id.to_owned());
    }
    if id != DEFAULT_ACCOUNT_PROVIDER_ID {
        return None;
    }
    let mapped = config
        .default_openai_account
        .as_ref()
        .and_then(|mapping| mapping.instance_id());
    if let Some(mapped) = mapped {
        return config
            .providers
            .iter()
            .any(|provider| provider.id == mapped && provider.is_default_account_binding())
            .then(|| mapped.to_owned());
    }
    config
        .providers
        .iter()
        .find(|provider| provider.is_default_account_binding())
        .map(|provider| provider.id.clone())
}

fn resolved_provider_id(config: &StoredGatewayConfig, id: &str) -> anyhow::Result<String> {
    resolve_provider_id(config, id).ok_or_else(|| anyhow::anyhow!("unknown provider: {id}"))
}

/// The instance that carries the default ChatGPT account, if this configuration
/// still holds one. Read-only: it projects the account when the configuration
/// predates the migration, exactly like the runtime does.
pub fn default_account_provider() -> anyhow::Result<Option<ProviderDefinition>> {
    Ok(crate::config::effective_stored_config()?
        .providers
        .into_iter()
        .find(ProviderDefinition::is_default_account_binding))
}

/// Whether an operator-supplied provider ID names the default ChatGPT account.
///
/// `official` keeps meaning the default account even after it was removed, so
/// the published commands stay valid; the answer is then just "no instance".
pub fn is_default_account_reference(id: &str) -> anyhow::Result<bool> {
    if id == DEFAULT_ACCOUNT_PROVIDER_ID {
        return Ok(true);
    }
    Ok(default_account_provider()?.is_some_and(|provider| provider.id == id))
}

pub fn reorder_provider_config(
    config: &mut StoredGatewayConfig,
    ids: &[String],
) -> anyhow::Result<()> {
    require_providers(config)?;
    let ids = ids
        .iter()
        .map(|id| resolved_provider_id(config, id))
        .collect::<anyhow::Result<Vec<_>>>()?;
    anyhow::ensure!(
        ids.len() == config.providers.len(),
        "provider reorder requires all {} provider IDs in the desired order",
        config.providers.len()
    );
    let mut seen = HashSet::new();
    for id in &ids {
        anyhow::ensure!(
            seen.insert(id),
            "provider reorder contains duplicate provider ID: {id}"
        );
        anyhow::ensure!(
            config.providers.iter().any(|provider| provider.id == *id),
            "unknown provider: {id}"
        );
    }
    let mut reordered = Vec::with_capacity(config.providers.len());
    let mut remaining = std::mem::take(&mut config.providers);
    for id in &ids {
        let index = remaining
            .iter()
            .position(|provider| provider.id == *id)
            .ok_or_else(|| anyhow::anyhow!("unknown or duplicate provider ID: {id}"))?;
        reordered.push(remaining.remove(index));
    }
    config.providers = reordered;
    Ok(())
}

pub fn remove_provider_config(
    config: &mut StoredGatewayConfig,
    id: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    let index = config
        .providers
        .iter()
        .position(|provider| provider.id == id)
        .ok_or_else(|| anyhow::anyhow!("unknown provider: {id}"))?;
    let provider = &config.providers[index];
    // A generated successor can inherit this exact id. Do not let an explicit
    // data-sharing choice silently switch accounts when its owner is removed.
    if let Some(profile) = config
        .fusion_profiles
        .iter()
        .filter(|p| p.mode == crate::config::FusionMode::Coordinator)
        .find(|p| {
            [&p.planner_model, &p.final_model]
                .into_iter()
                .any(|reference| {
                    (provider.is_default_account_binding()
                        && reference.starts_with(crate::config::OFFICIAL_MODEL_PREFIX))
                        || provider
                            .selected_models
                            .iter()
                            .chain(provider.cached_models.iter().map(|m| &m.id))
                            .any(|model| {
                                let slug = catalog_model_slug(model, id);
                                *reference == slug
                                    || *reference == crate::provider::flat_model_id(&slug)
                            })
                })
        })
    {
        anyhow::bail!(
            "edit or remove coordinator route {} before removing provider {id}",
            profile.model_slug()
        );
    }
    let removed = config.providers.remove(index);
    config.provider_ech.remove(id);
    if removed.is_default_account_binding() {
        // Record the removal in the same commit, so the next read does not
        // project the account back from its still untouched login file. The
        // credential itself is not ours to delete.
        let mut mapping = DefaultOpenAiAccount::new(removed.id.clone());
        mapping.suppress();
        config.default_openai_account = Some(mapping);
    }
    let Some(preset_id) = removed.preset_id else {
        return Ok(Vec::new());
    };
    let preset = ProviderPreset::parse(&preset_id)?;
    if matches!(
        preset,
        ProviderPreset::OpenAi
            | ProviderPreset::ChatGptApi
            | ProviderPreset::Agy
            | ProviderPreset::Kiro
            | ProviderPreset::ClaudeCode
            | ProviderPreset::GeminiCli
            | ProviderPreset::Copilot
    ) {
        return Ok(Vec::new());
    }
    compact_generated_provider_ids(config, preset)
}

fn compact_generated_provider_ids(
    config: &mut StoredGatewayConfig,
    preset: ProviderPreset,
) -> anyhow::Result<Vec<(String, String)>> {
    let base_id = preset.default_id();
    let mut generated = config
        .providers
        .iter()
        .enumerate()
        .filter_map(|(index, provider)| {
            (provider.preset_id.as_deref() == Some(preset.as_str()))
                .then(|| generated_provider_ordinal(&provider.id, base_id))
                .flatten()
                .map(|ordinal| (ordinal, index))
        })
        .collect::<Vec<_>>();
    generated.sort_unstable_by_key(|(ordinal, _)| *ordinal);
    let renames = generated
        .into_iter()
        .enumerate()
        .filter_map(|(position, (_, provider_index))| {
            let new_id = if position == 0 {
                base_id.to_owned()
            } else {
                format!("{base_id}-{}", position + 1)
            };
            let old_id = config.providers[provider_index].id.clone();
            (old_id != new_id).then_some((provider_index, old_id, new_id))
        })
        .collect::<Vec<_>>();
    let mut model_renames = HashMap::new();
    for (provider_index, old_id, new_id) in &renames {
        let provider = &config.providers[*provider_index];
        for model_id in provider
            .selected_models
            .iter()
            .chain(provider.cached_models.iter().map(|model| &model.id))
        {
            let old = catalog_model_slug(model_id, old_id);
            let new = catalog_model_slug(model_id, new_id);
            if old.contains('/') {
                model_renames.insert(
                    crate::provider::flat_model_id(&old),
                    crate::provider::flat_model_id(&new),
                );
            }
            model_renames.insert(old, new);
        }
    }
    let ech_settings: Vec<_> = renames
        .iter()
        .map(|(_, old_id, _)| config.provider_ech.remove(old_id))
        .collect();
    for ((provider_index, _, new_id), settings) in renames.iter().zip(ech_settings) {
        config.providers[*provider_index].id.clone_from(new_id);
        if let Some(settings) = settings {
            config.provider_ech.insert(new_id.clone(), settings);
        }
    }
    for profile in &mut config.fusion_profiles {
        for reference in profile.panel_models.iter_mut().chain([
            &mut profile.judge_model,
            &mut profile.final_model,
            &mut profile.planner_model,
        ]) {
            if let Some(new_reference) = model_renames.get(reference) {
                reference.clone_from(new_reference);
            }
        }
        for route in &mut profile.time_routes {
            if let Some(new_reference) = model_renames.get(&route.model) {
                route.model.clone_from(new_reference);
            }
        }
    }
    for route in &mut config.failover_routes {
        for reference in std::iter::once(&mut route.source).chain(route.fallbacks.iter_mut()) {
            if let Some(new_reference) = model_renames.get(reference) {
                reference.clone_from(new_reference);
            }
        }
    }
    Ok(renames
        .into_iter()
        .map(|(_, old_id, new_id)| (old_id, new_id))
        .collect())
}

fn generated_provider_ordinal(id: &str, base_id: &str) -> Option<usize> {
    if id == base_id {
        return Some(1);
    }
    id.strip_prefix(base_id)?
        .strip_prefix('-')?
        .parse::<usize>()
        .ok()
        .filter(|ordinal| *ordinal >= 2)
}
