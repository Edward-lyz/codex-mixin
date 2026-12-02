use std::collections::BTreeMap;

use anyhow::Context;
use codex_mixin::catalog::apply_official_context_overrides;
use codex_mixin::provider::{ModelDiscoveryChanges, ModelSelectionMode, redact_provider_error};
use serde_json::json;

use crate::cli::commands::providers::official_models::{
    available_official_ids, load_official_catalog, load_official_models, refresh_official_models,
    same_account_catalog,
};
use crate::cli::commands::providers::{
    TestProviderOptions, mutate_and_invalidate, normalize_model_ids,
};
use crate::cli::refresh_default_managed_codex_catalog;

/// `official` still names the default ChatGPT account; the canonical provider
/// instance ID names the same account once the projection exists.
fn is_default_account(id: &str) -> anyhow::Result<bool> {
    codex_mixin::application::provider::is_default_account_reference(id)
}

/// Probe bookkeeping writes by provider ID, so the published alias is resolved
/// before the probe records anything.
fn resolve_provider(id: &str) -> anyhow::Result<String> {
    let config = crate::cli::commands::providers::required_config()?;
    codex_mixin::application::provider::resolve_provider_id(&config, id)
        .ok_or_else(|| anyhow::anyhow!("unknown provider: {id}"))
}

pub(crate) async fn discover_models(id: &str) -> anyhow::Result<()> {
    let changes = discover_models_with_output(id, false).await?;
    if is_default_account(id)? {
        // Account-only metadata such as speed tiers is not represented by
        // ProviderModel, so it can change without a model-list delta.
        refresh_default_managed_codex_catalog().await?;
        crate::cli::sync_installed_client_models()?;
        return Ok(());
    }
    if !changes.auto_selected.is_empty() {
        probe_new_models(id, &changes.auto_selected, false).await?;
    }
    if !changes.added.is_empty() || !changes.removed.is_empty() || !changes.updated.is_empty() {
        sync_model_clients().await?;
    }
    Ok(())
}

pub(crate) async fn discover_models_with_output(
    id: &str,
    quiet: bool,
) -> anyhow::Result<ModelDiscoveryChanges> {
    if is_default_account(id)? {
        crate::cli::progress_step("Refreshing model list for provider official");
        let previous_catalog = load_official_catalog()?;
        let previous_models = load_official_models()?;
        let count = refresh_official_models().await?;
        let current_models = load_official_models()?;
        let current_catalog = load_official_catalog()?;
        let comparable = previous_catalog
            .as_ref()
            .zip(current_catalog.as_ref())
            .is_some_and(|(previous, current)| same_account_catalog(previous, current));
        let changes = if comparable {
            apply_official_model_refresh(&previous_models, &current_models)?
        } else {
            // Establish a new baseline without claiming that another source's
            // models were retired or changing the user's selection.
            ModelDiscoveryChanges {
                updated: current_models
                    .iter()
                    .map(|model| model.id.clone())
                    .collect(),
                ..Default::default()
            }
        };
        crate::cli::progress_step(&format!(
            "Model refresh complete for official: {count} available"
        ));
        if !quiet {
            println!("provider models refreshed: official ({count} available)");
        }
        return Ok(changes);
    }
    // A login Mixin found but has not saved yet becomes refreshable here.
    codex_mixin::application::provider::adopt_local_logins()?;
    crate::cli::progress_step(&format!("Refreshing model list for provider {id}"));
    let refreshed =
        match codex_mixin::application::provider::discovery::refresh_provider_models(id).await {
            Ok(refreshed) => refreshed,
            Err(error) => {
                if let Ok(provider) = codex_mixin::application::provider::provider_for_refresh(id) {
                    let safe_error = redact_provider_error(&provider, &format!("{error:#}"));
                    crate::cli::progress_step(&format!(
                        "Model refresh failed for {id}: {}",
                        safe_error
                            .lines()
                            .next()
                            .unwrap_or("model discovery failed")
                    ));
                }
                return Err(error);
            }
        };
    crate::cli::progress_step(&format!(
        "Model refresh complete for {id}: {} available",
        refreshed.model_count
    ));
    if !quiet {
        println!(
            "provider models refreshed: {id} ({} available)",
            refreshed.model_count
        );
        if let Some(url) = refreshed.quota_url {
            println!("provider quota endpoint detected: {id} ({url})");
        }
        print_route_reference_issues();
    }
    Ok(refreshed.changes)
}

fn print_route_reference_issues() {
    let stored = match codex_mixin::config::load_stored_config() {
        Ok(Some(stored)) => stored,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "stored config reload failed after provider refresh"
            );
            return;
        }
    };
    let issues = match codex_mixin::application::routing::route_reference_issues(&stored) {
        Ok(issues) => issues,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "model route reference check failed after provider refresh"
            );
            return;
        }
    };
    for issue in issues {
        let state = if stored.disabled_routes.contains(&issue.model) {
            "disabled"
        } else {
            "enabled"
        };
        println!(
            "model route {} is {state}: missing provider model(s): {}; restore them upstream or edit the route, then run `codex-mixin route enable --model {}`",
            issue.model,
            issue.missing_models.join(", "),
            issue.model
        );
    }
}

pub(in crate::cli) fn apply_official_model_refresh(
    previous_models: &[codex_mixin::provider::ProviderModel],
    current_models: &[codex_mixin::provider::ProviderModel],
) -> anyhow::Result<ModelDiscoveryChanges> {
    if previous_models.is_empty() {
        return Ok(ModelDiscoveryChanges {
            updated: current_models
                .iter()
                .map(|model| model.id.clone())
                .collect(),
            ..Default::default()
        });
    }
    let previous_ids = previous_models
        .iter()
        .map(|model| (model.id.as_str(), model))
        .collect::<std::collections::HashMap<_, _>>();
    let current_ids = current_models
        .iter()
        .map(|model| model.id.as_str())
        .collect::<std::collections::HashSet<_>>();
    let changes = ModelDiscoveryChanges {
        updated: current_models
            .iter()
            .filter(|model| {
                previous_ids
                    .get(model.id.as_str())
                    .is_some_and(|previous| **previous != **model)
            })
            .map(|model| model.id.clone())
            .collect(),
        added: current_models
            .iter()
            .filter(|model| !previous_ids.contains_key(model.id.as_str()))
            .map(|model| model.id.clone())
            .collect(),
        removed: previous_models
            .iter()
            .filter(|model| !current_ids.contains(model.id.as_str()))
            .map(|model| model.id.clone())
            .collect(),
        auto_selected: Vec::new(),
    };
    // Availability is an observation, not a request to edit model selections.
    Ok(changes)
}

pub(crate) async fn probe_selected_models(id: &str) -> anyhow::Result<()> {
    probe_models(id, None, false, false, true).await
}

/// Probe newly added or selected models automatically. Probes are paid
/// completions, so a disabled provider is skipped; its selected models are
/// probed by the gateway once the provider is enabled again.
pub(crate) async fn probe_new_models(
    id: &str,
    model_ids: &[String],
    refresh_clients: bool,
) -> anyhow::Result<()> {
    let config = crate::cli::commands::providers::required_config()?;
    let id = codex_mixin::application::provider::resolve_provider_id(&config, id)
        .ok_or_else(|| anyhow::anyhow!("unknown provider: {id}"))?;
    let provider = config
        .providers
        .iter()
        .find(|provider| provider.id == id)
        .ok_or_else(|| anyhow::anyhow!("unknown provider: {id}"))?;
    if matches!(provider.preset_id.as_deref(), Some("agy" | "kiro")) {
        return Ok(());
    }
    if !provider.enabled {
        tracing::info!(
            provider_id = %id,
            models = model_ids.join(","),
            "skipping automatic capability probe for a disabled provider"
        );
        crate::cli::progress_step(&format!(
            "Skipping capability probing for disabled provider {id}"
        ));
        return Ok(());
    }
    probe_models(&id, Some(model_ids), true, true, refresh_clients).await
}

async fn probe_models(
    id: &str,
    model_ids: Option<&[String]>,
    quiet: bool,
    fallback_only: bool,
    refresh_clients: bool,
) -> anyhow::Result<()> {
    let id = resolve_provider(id)?;
    let summary = codex_mixin::application::provider::models::probe_provider_models(
        &id,
        model_ids,
        fallback_only,
        refresh_clients,
    )
    .await?;
    if refresh_clients {
        sync_model_clients().await?;
    }
    crate::cli::progress_step(&format!(
        "Capability probing complete for {id}: {} models checked",
        summary.attempted
    ));
    if !quiet {
        println!(
            "provider capabilities probed: {id} ({} models checked, {} reachable, {} indeterminate)",
            summary.attempted, summary.supported, summary.indeterminate
        );
    }
    Ok(())
}

async fn sync_model_clients() -> anyhow::Result<()> {
    crate::cli::progress_step("Refreshing connected client model catalogs");
    codex_mixin::application::provider::after_provider_commit_async(
        "Codex model catalog synchronization",
        refresh_default_managed_codex_catalog(),
    )
    .await?;
    let refreshed_clients = codex_mixin::application::provider::after_provider_commit(
        "client model synchronization",
        crate::cli::sync_installed_client_models,
    )?;
    for client in &refreshed_clients {
        crate::cli::progress_step(&format!(
            "{client} models refreshed; restart {client} to reload"
        ));
    }
    Ok(())
}

pub(crate) async fn test_provider(options: TestProviderOptions) -> anyhow::Result<()> {
    let id = options.id.clone();
    let result = codex_mixin::application::provider::models::test_provider(
        codex_mixin::application::provider::models::TestProviderInput {
            id: options.id,
            key: options.key,
            aws_access_key_id: options.aws_access_key_id,
            aws_secret_access_key: options.aws_secret_access_key,
            aws_session_token: options.aws_session_token,
            aws_region: options.aws_region,
            base_url: options.base_url,
            baidu_auth_bridge: options.baidu_auth_bridge,
            ducx_executable: options.ducx_executable,
        },
    )
    .await?;
    let mode = result.mode;
    let model_count = result.model_count;
    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "provider_id": id,
                "ok": true,
                "mode": match mode {
                    codex_mixin::application::provider::models::ProviderTestMode::Configuration => "configuration",
                    codex_mixin::application::provider::models::ProviderTestMode::ModelsEndpoint => "models_endpoint",
                },
                "model_count": model_count,
                "paid_inference_performed": false,
            }))?
        );
    } else if mode == codex_mixin::application::provider::models::ProviderTestMode::Configuration {
        println!(
            "provider test ok: {id} (static model source; configuration only, no paid inference)"
        );
    } else {
        println!("provider test ok: {id} ({model_count} models)");
    }
    Ok(())
}

pub(crate) async fn select_models(
    id: &str,
    models: Vec<String>,
    model_contexts: Vec<String>,
    clear_model_contexts: Vec<String>,
    model_order: Option<codex_mixin::provider::ModelOrder>,
) -> anyhow::Result<()> {
    let models = normalize_model_ids(models)?;
    let model_contexts = parse_model_contexts(model_contexts)?;
    let clear_model_contexts = normalize_model_ids(clear_model_contexts)?;
    let selected_count = models.len();
    for model in &clear_model_contexts {
        anyhow::ensure!(
            !model_contexts.contains_key(model),
            "model context override is both set and cleared: {model}"
        );
    }
    if is_default_account(id)? {
        let available_models = load_official_models()?;
        let available_ids = available_official_ids(&available_models);
        for model in &models {
            anyhow::ensure!(
                available_ids.contains(model.as_str()),
                "official provider has no known model {model}; refresh the OpenAI model list first"
            );
        }
        for model in model_contexts.keys() {
            anyhow::ensure!(
                available_ids.contains(model.as_str()),
                "official provider has no known model {model}; refresh the OpenAI model list first"
            );
        }
        if !model_contexts.is_empty() {
            let mut catalog = load_official_catalog()?.context(
                "official model catalog is missing; refresh the OpenAI model list first",
            )?;
            apply_official_context_overrides(&mut catalog, &model_contexts)?;
        }
        let context_only = models.is_empty()
            && (!model_contexts.is_empty()
                || !clear_model_contexts.is_empty()
                || model_order.is_some());
        mutate_and_invalidate(|config| {
            if let Some(order) = model_order {
                config.official_model_order = order;
            } else if !context_only {
                config.official_model_order = codex_mixin::provider::ModelOrder::Manual;
            }
            if !context_only {
                config.official_selected_models = Some(models);
            } else if model_order == Some(codex_mixin::provider::ModelOrder::Manual)
                && config.official_selected_models.is_none()
            {
                let mut selected = available_models
                    .iter()
                    .map(|model| model.id.clone())
                    .collect::<Vec<_>>();
                codex_mixin::provider::ModelOrder::Family.apply(&mut selected);
                config.official_selected_models = Some(selected);
            }
            if let Some(models) = &mut config.official_selected_models {
                config.official_model_order.apply(models);
            }
            config.official_model_contexts.extend(model_contexts);
            for model in clear_model_contexts {
                config.official_model_contexts.remove(&model);
            }
            // The default account is an ordinary instance now, and the runtime
            // and the managed Codex catalog read that instance. Keep the legacy
            // view and the instance in one commit so they cannot drift apart; an
            // absent instance (removed account) is never recreated here.
            if let Some(provider) = config
                .providers
                .iter_mut()
                .find(|provider| provider.is_default_account_binding())
            {
                provider.model_order = config.official_model_order;
                provider.model_context_overrides = config.official_model_contexts.clone();
                match &config.official_selected_models {
                    Some(selected) => {
                        provider.model_selection = ModelSelectionMode::Selected;
                        provider.selected_models = selected.clone();
                        provider.apply_model_order();
                    }
                    None => {
                        provider.model_selection = ModelSelectionMode::All;
                        provider.selected_models.clear();
                    }
                }
                provider.validate()?;
            }
            Ok(())
        })?;
        if context_only && model_order.is_some() {
            println!("official model order and settings updated");
        } else if context_only {
            println!("official model context windows updated");
        } else {
            println!("provider models selected: {id} ({selected_count})");
        }
        return sync_model_clients().await;
    }
    let context_only = models.is_empty()
        && (!model_contexts.is_empty()
            || !clear_model_contexts.is_empty()
            || model_order.is_some());
    let models_to_probe = codex_mixin::application::provider::models::select_provider_models(
        id,
        models,
        model_contexts,
        clear_model_contexts,
        model_order,
    )?;
    if !models_to_probe.is_empty() {
        probe_new_models(id, &models_to_probe, false).await?;
    }
    sync_model_clients().await?;
    if context_only && model_order.is_some() {
        println!("provider model order and settings updated: {id}");
    } else if context_only {
        println!("provider model context windows updated: {id}");
    } else {
        println!("provider models selected: {id} ({selected_count})");
    }
    Ok(())
}

fn parse_model_contexts(values: Vec<String>) -> anyhow::Result<BTreeMap<String, u64>> {
    let mut contexts = BTreeMap::new();
    for value in values {
        let (model_id, context_window) = value
            .rsplit_once('=')
            .ok_or_else(|| anyhow::anyhow!("model context must use MODEL=TOKENS: {value}"))?;
        let model_id =
            crate::cli::commands::providers::required("model context model", model_id.to_owned())?;
        let context_window = context_window.trim().parse::<u64>().with_context(|| {
            format!("invalid context window for model {model_id}: {context_window}")
        })?;
        anyhow::ensure!(
            context_window > 0,
            "model context window must be greater than zero: {model_id}"
        );
        anyhow::ensure!(
            contexts.insert(model_id.clone(), context_window).is_none(),
            "duplicate model context override: {model_id}"
        );
    }
    Ok(contexts)
}
