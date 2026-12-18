//! Model routes: one view over the three ways a requested model can be
//! redirected. Fusion and schedule routes are virtual models stored as fusion
//! profiles; failover routes attach to an existing provider or official model.
//! Every route is identified by the model clients request (its entry model).

use serde::{Deserialize, Serialize};

use crate::config::{
    FailoverActivity, FailoverRoute, FusionMode, FusionProfile, OFFICIAL_MODEL_PREFIX,
    StoredGatewayConfig, load_failover_activity, load_stored_config, mutate_stored_config,
};
use crate::provider::{ProviderDefinition, ProviderRegistry};
use crate::web_search::WebSearchCapabilities;

use super::error::OperationError;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelRoute {
    /// Virtual model that queries panel models in parallel and merges them.
    Fusion(FusionProfile),
    /// Virtual model that forwards to a different model by local time of day.
    Schedule(FusionProfile),
    /// Retry an existing model's failed request against fallback models.
    Failover(FailoverRoute),
}

impl ModelRoute {
    /// The model clients request to enter this route.
    pub fn model(&self) -> String {
        match self {
            Self::Fusion(profile) | Self::Schedule(profile) => profile.model_slug(),
            Self::Failover(route) => route.entry_model(),
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Fusion(_) => "fusion",
            Self::Schedule(_) => "schedule",
            Self::Failover(_) => "failover",
        }
    }

    fn from_profile(profile: FusionProfile) -> Self {
        match profile.mode {
            FusionMode::Orchestration => Self::Fusion(profile),
            FusionMode::TimeRotation => Self::Schedule(profile),
        }
    }

    /// The route kind decides the stored fusion mode, so callers never need
    /// to keep `kind` and `mode` in sync.
    fn normalized(self) -> Self {
        match self {
            Self::Fusion(mut profile) => {
                profile.mode = FusionMode::Orchestration;
                Self::Fusion(profile)
            }
            Self::Schedule(mut profile) => {
                profile.mode = FusionMode::TimeRotation;
                Self::Schedule(profile)
            }
            route @ Self::Failover(_) => route,
        }
    }

    fn validate(&self) -> anyhow::Result<()> {
        match self {
            Self::Fusion(profile) | Self::Schedule(profile) => profile.validate(),
            Self::Failover(route) => route.validate(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RouteEntry {
    pub model: String,
    pub enabled: bool,
    /// Provider models referenced by this route that are not currently in any
    /// provider catalog. Disabled routes keep their references unchanged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_models: Vec<String>,
    #[serde(flatten)]
    pub route: ModelRoute,
    /// Latest failover activity recorded by the gateway, for failover routes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<FailoverActivity>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteReferenceIssue {
    pub model: String,
    pub missing_models: Vec<String>,
}

/// Finds routes whose model references no longer resolve against the current
/// provider catalogs. This includes disabled routes so the reason stays
/// visible while their configuration is retained.
pub fn route_reference_issues(
    stored: &StoredGatewayConfig,
) -> anyhow::Result<Vec<RouteReferenceIssue>> {
    let providers = ProviderRegistry::new(stored.providers.clone())?;
    let mut issues = Vec::new();
    for route in stored
        .fusion_profiles
        .iter()
        .cloned()
        .map(ModelRoute::from_profile)
        .chain(
            stored
                .failover_routes
                .iter()
                .cloned()
                .map(ModelRoute::Failover),
        )
    {
        let missing_models = missing_route_models(
            &route,
            &providers,
            crate::config::stored_default_openai_provider(stored),
        );
        if !missing_models.is_empty() {
            issues.push(RouteReferenceIssue {
                model: route.model(),
                missing_models,
            });
        }
    }
    Ok(issues)
}

/// Disables enabled routes that can no longer run after a catalog change.
/// A failover route can run if any member is available. Partial failures
/// remain visible through route_reference_issues.
pub(crate) fn disable_unavailable_routes(
    config: &mut StoredGatewayConfig,
) -> anyhow::Result<Vec<RouteReferenceIssue>> {
    let issues = route_reference_issues(config)?;
    let mut disabled = Vec::new();
    for issue in issues {
        if config.disabled_routes.contains(&issue.model)
            || config.failover_routes.iter().any(|route| {
                route.entry_model() == issue.model
                    && issue.missing_models.len() < route.models().count()
            })
        {
            continue;
        }
        tracing::warn!(
            route = %issue.model,
            missing_models = ?issue.missing_models,
            "model route disabled because referenced provider models are unavailable"
        );
        config.disabled_routes.push(issue.model.clone());
        disabled.push(issue);
    }
    Ok(disabled)
}

fn missing_route_models(
    route: &ModelRoute,
    providers: &ProviderRegistry,
    default: Option<&ProviderDefinition>,
) -> Vec<String> {
    let references = match route {
        ModelRoute::Fusion(profile) | ModelRoute::Schedule(profile) => profile.referenced_models(),
        ModelRoute::Failover(route) => {
            return route
                .models()
                .filter(|reference| {
                    crate::config::resolve_failover_target(reference, providers, default).is_none()
                })
                .cloned()
                .collect();
        }
    };
    missing_model_references(references, providers, default)
}

fn missing_model_references<'a>(
    references: impl IntoIterator<Item = &'a str>,
    providers: &ProviderRegistry,
    default: Option<&ProviderDefinition>,
) -> Vec<String> {
    let mut missing = Vec::new();
    for reference in references {
        let available = match reference.strip_prefix(OFFICIAL_MODEL_PREFIX) {
            Some(model) => default.is_none_or(|provider| {
                crate::config::validate_official_model_selection(provider, model).is_ok()
            }),
            None => providers.resolve(reference).is_some(),
        };
        if !available && !missing.iter().any(|existing| existing == reference) {
            missing.push(reference.to_owned());
        }
    }
    missing
}

pub fn list_routes() -> anyhow::Result<Vec<RouteEntry>> {
    let stored = load_stored_config()?.unwrap_or_default();
    let issues = route_reference_issues(&stored)?;
    let mut activity = load_failover_activity()?;
    let mut routes: Vec<_> = stored
        .fusion_profiles
        .iter()
        .cloned()
        .map(ModelRoute::from_profile)
        .chain(
            stored
                .failover_routes
                .iter()
                .cloned()
                .map(ModelRoute::Failover),
        )
        .map(|route| RouteEntry {
            enabled: !stored.disabled_routes.contains(&route.model()),
            missing_models: issues
                .iter()
                .find(|issue| issue.model == route.model())
                .map(|issue| issue.missing_models.clone())
                .unwrap_or_default(),
            activity: match &route {
                ModelRoute::Failover(failover) => activity.remove(&failover.entry_model()),
                _ => None,
            },
            model: route.model(),
            route,
        })
        .collect();
    routes.sort_by_key(|entry| {
        stored
            .route_order
            .iter()
            .position(|model| model == &entry.model)
            .unwrap_or(usize::MAX)
    });
    Ok(routes)
}

pub fn get_route(model: &str) -> anyhow::Result<Option<RouteEntry>> {
    Ok(list_routes()?
        .into_iter()
        .find(|entry| entry.model == model))
}

/// Save a route. `replace_model` names the entry model being edited, so a
/// renamed or re-kinded route replaces the old one in a single commit.
pub fn set_route(route: ModelRoute, replace_model: Option<&str>) -> Result<String, OperationError> {
    let route = route.normalized();
    route
        .validate()
        .map_err(|source| OperationError::BeforeCommit { source })?;
    let model = route.model();
    mutate_stored_config(|config| {
        let previous = replace_model.unwrap_or(&model);
        // An explicit rename must never remove one entry and overwrite another,
        // including a different route kind in the other collection.
        if previous != model && contains_route(config, previous) && contains_route(config, &model) {
            anyhow::bail!(
                "cannot replace model route {previous}: a separate route already uses {model}"
            );
        }
        upsert_route(config, route, previous)?;
        if previous != model {
            for entry in &mut config.disabled_routes {
                if entry == previous {
                    entry.clone_from(&model);
                }
            }
            for entry in &mut config.route_order {
                if entry == previous {
                    entry.clone_from(&model);
                }
            }
        }
        Ok(())
    })
    .map_err(|source| OperationError::BeforeCommit { source })?;
    invalidate_caches()?;
    Ok(model)
}

pub fn delete_route(model: &str) -> Result<String, OperationError> {
    mutate_stored_config(|config| {
        if remove_route(config, model) {
            Ok(())
        } else {
            anyhow::bail!("model route not found: {model}")
        }
    })
    .map_err(|source| OperationError::BeforeCommit { source })?;
    invalidate_caches()?;
    Ok(model.to_owned())
}

/// Enable or disable a saved route without discarding its settings.
pub fn set_route_enabled(model: &str, enabled: bool) -> Result<(), OperationError> {
    mutate_stored_config(|config| {
        anyhow::ensure!(
            contains_route(config, model),
            "model route not found: {model}"
        );
        config.disabled_routes.retain(|entry| entry != model);
        if !enabled {
            config.disabled_routes.push(model.to_owned());
        }
        Ok(())
    })
    .map_err(|source| OperationError::BeforeCommit { source })?;
    invalidate_caches()
}

/// Persist the complete order shown by route list consumers.
pub fn reorder_routes(models: &[String]) -> Result<(), OperationError> {
    mutate_stored_config(|config| {
        let existing: std::collections::HashSet<_> = config
            .fusion_profiles
            .iter()
            .map(FusionProfile::model_slug)
            .chain(
                config
                    .failover_routes
                    .iter()
                    .map(FailoverRoute::entry_model),
            )
            .collect();
        let requested: std::collections::HashSet<_> = models.iter().cloned().collect();
        anyhow::ensure!(
            requested == existing && requested.len() == models.len(),
            "route order must contain every configured route exactly once"
        );
        config.route_order = models.to_vec();
        Ok(())
    })
    .map_err(|source| OperationError::BeforeCommit { source })
}

fn invalidate_caches() -> Result<(), OperationError> {
    WebSearchCapabilities::clear_default_cache()
        .map(|_| ())
        .map_err(|source| OperationError::AfterCommit {
            stage: "model route cache invalidation",
            source,
        })
}

fn contains_route(config: &StoredGatewayConfig, model: &str) -> bool {
    config
        .fusion_profiles
        .iter()
        .any(|profile| profile.model_slug() == model)
        || config
            .failover_routes
            .iter()
            .any(|route| route.entry_model() == model)
}

fn remove_route(config: &mut StoredGatewayConfig, model: &str) -> bool {
    let before = config.fusion_profiles.len() + config.failover_routes.len();
    config
        .fusion_profiles
        .retain(|profile| profile.model_slug() != model);
    config
        .failover_routes
        .retain(|route| route.entry_model() != model);
    let removed = before != config.fusion_profiles.len() + config.failover_routes.len();
    if removed {
        config.disabled_routes.retain(|entry| entry != model);
        config.route_order.retain(|entry| entry != model);
    }
    removed
}

/// Replace in place when the edited route stays in the same collection so the
/// order of existing routes is preserved; otherwise drop the old entry and
/// append. A duplicate created by a rename is rejected by config validation.
fn upsert_route(
    config: &mut StoredGatewayConfig,
    route: ModelRoute,
    previous: &str,
) -> anyhow::Result<()> {
    match route {
        ModelRoute::Fusion(profile) | ModelRoute::Schedule(profile) => {
            config
                .failover_routes
                .retain(|route| route.entry_model() != previous);
            let profiles = &mut config.fusion_profiles;
            let index = profiles
                .iter()
                .position(|current| current.model_slug() == previous)
                .or_else(|| profiles.iter().position(|current| current.id == profile.id));
            match index {
                Some(index) => profiles[index] = profile,
                None => profiles.push(profile),
            }
        }
        ModelRoute::Failover(route) => {
            let default_openai = crate::config::stored_default_openai_provider(config).cloned();
            let routes = &mut config.failover_routes;
            let index = routes
                .iter()
                .position(|current| current.entry_model() == previous)
                .or_else(|| {
                    routes.iter().position(|current| {
                        current.id.is_none() && route.id.is_none() && current.source == route.source
                    })
                });
            validate_failover_edit(
                &route,
                index.map(|i| &routes[i]),
                &config.providers,
                default_openai.as_ref(),
            )?;
            config
                .fusion_profiles
                .retain(|profile| profile.model_slug() != previous);
            match index {
                Some(index) => routes[index] = route,
                None => routes.push(route),
            }
        }
    }
    Ok(())
}

/// Directory drift may leave a previously saved member unavailable. Only an
/// explicit selection (including promoting a backup to source) must resolve
/// now; the same stored route can still be renamed, reordered or repaired.
fn validate_failover_edit(
    route: &FailoverRoute,
    previous: Option<&FailoverRoute>,
    providers: &[ProviderDefinition],
    default: Option<&ProviderDefinition>,
) -> anyhow::Result<()> {
    let changed_source = previous
        .is_none_or(|old| old.source != route.source)
        .then_some(route.source.as_str());
    let added_backups = route.fallbacks.iter().filter(|&reference| {
        previous.is_none_or(|old| old.models().all(|saved| saved != reference))
    });
    let mut selected = changed_source
        .into_iter()
        .chain(added_backups.map(String::as_str))
        .peekable();
    if selected.peek().is_none() {
        return Ok(());
    }

    let registry = ProviderRegistry::new(providers.to_vec())?;
    let missing = missing_model_references(selected, &registry, default);
    anyhow::ensure!(
        missing.is_empty(),
        "failover route {} cannot select unavailable models: {}",
        route.entry_model(),
        missing.join(", ")
    );
    Ok(())
}
