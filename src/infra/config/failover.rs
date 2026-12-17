use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{FUSION_MODEL_PREFIX, LEGACY_FUSION_MODEL_PREFIX, OFFICIAL_MODEL_PREFIX};
use crate::provider::ProviderRegistry;

pub const MAX_FAILOVER_FALLBACKS: usize = 4;

/// What a failover route last did, keyed by route entry model. The gateway writes
/// it when the answering model changes or a switch happens; the app shows it.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FailoverActivity {
    /// Model that answered the latest request; `None` when every model failed.
    pub served: Option<String>,
    /// When `served` last changed.
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_switch: Option<FailoverSwitch>,
}

/// The most recent request that left the source model.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FailoverSwitch {
    pub at_ms: u64,
    /// Models that failed, in the order they were tried.
    pub failed: Vec<String>,
    pub served: Option<String>,
    /// Short cause of the source model's failure, such as `429 Too Many Requests`.
    pub reason: String,
}

fn failover_activity_path() -> PathBuf {
    super::stored_config_path().with_file_name("failover-activity.json")
}

pub(crate) fn load_failover_activity() -> anyhow::Result<BTreeMap<String, FailoverActivity>> {
    match std::fs::read(failover_activity_path()) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn save_failover_activity(
    activity: &BTreeMap<String, FailoverActivity>,
) -> anyhow::Result<()> {
    let payload = serde_json::to_vec(activity)?;
    crate::platform::write_owner_only(&failover_activity_path(), &payload)?;
    Ok(())
}

/// Explicit failover: when `source` fails before producing output (429, 5xx,
/// connection, timeout, or a missing catalog entry), the gateway retries against each
/// fallback in order. References use the same format as fusion profiles:
/// a provider catalog slug or `official:<model>`.
///
/// With an `id` the route is also a virtual model `auto/<id>` that clients
/// can pick by name; it enters at `source` like a direct request.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FailoverRoute {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub source: String,
    pub fallbacks: Vec<String>,
}

impl FailoverRoute {
    /// The model clients request to enter this route.
    pub fn entry_model(&self) -> String {
        match &self.id {
            Some(id) => format!("{FUSION_MODEL_PREFIX}{id}"),
            None => self.source.clone(),
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        validate_reference(&self.source, &self.source)?;
        if let Some(id) = &self.id
            && (id.trim().is_empty() || id.contains('/'))
        {
            anyhow::bail!("failover route id must be non-empty and cannot contain '/'");
        }
        if self.fallbacks.is_empty() || self.fallbacks.len() > MAX_FAILOVER_FALLBACKS {
            anyhow::bail!(
                "failover route {} must have 1 to {MAX_FAILOVER_FALLBACKS} fallback models",
                self.source
            );
        }
        let mut seen = HashSet::with_capacity(self.fallbacks.len() + 1);
        seen.insert(self.source.as_str());
        for fallback in &self.fallbacks {
            validate_reference(&self.source, fallback)?;
            if !seen.insert(fallback.as_str()) {
                anyhow::bail!(
                    "failover route {} repeats model {fallback} (fallbacks must be unique and differ from the source)",
                    self.source
                );
            }
        }
        Ok(())
    }

    pub fn models(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.source).chain(&self.fallbacks)
    }
}

fn validate_reference(source: &str, reference: &str) -> anyhow::Result<()> {
    let canonical = reference
        .strip_prefix(OFFICIAL_MODEL_PREFIX)
        .unwrap_or(reference);
    if canonical.trim().is_empty() {
        anyhow::bail!("failover route {source} contains an empty model reference");
    }
    if canonical.starts_with(FUSION_MODEL_PREFIX)
        || canonical.starts_with(LEGACY_FUSION_MODEL_PREFIX)
    {
        anyhow::bail!("failover route {source} cannot reference virtual route model {reference}");
    }
    Ok(())
}

pub fn validate_failover_routes(routes: &[FailoverRoute]) -> anyhow::Result<()> {
    let mut sources = HashSet::with_capacity(routes.len());
    let mut ids = HashSet::with_capacity(routes.len());
    for route in routes {
        route.validate()?;
        if route.id.is_none() && !sources.insert(route.source.as_str()) {
            anyhow::bail!("duplicate failover route source: {}", route.source);
        }
        if let Some(id) = &route.id
            && !ids.insert(id.as_str())
        {
            anyhow::bail!("duplicate failover route id: {id}");
        }
    }
    Ok(())
}

pub fn validate_failover_model_references(
    routes: &[FailoverRoute],
    providers: &ProviderRegistry,
    default: Option<&crate::provider::ProviderDefinition>,
) -> anyhow::Result<()> {
    validate_resolvable_targets(routes, providers, default, false)
}

/// A provider retirement during an upgrade is distinct from a model delisting.
/// Keep affected legacy routes disabled rather than silently moving their traffic.
pub(super) fn validate_all_failover_model_references(
    routes: &[FailoverRoute],
    providers: &ProviderRegistry,
    default: Option<&crate::provider::ProviderDefinition>,
) -> anyhow::Result<()> {
    validate_resolvable_targets(routes, providers, default, true)
}

/// A bound account can be routable before its model catalog has been warmed.
pub(crate) fn resolve_failover_target<'a>(
    reference: &'a str,
    providers: &'a ProviderRegistry,
    default: Option<&'a crate::provider::ProviderDefinition>,
) -> Option<(&'a str, &'a str)> {
    if let Some(model) = reference.strip_prefix(OFFICIAL_MODEL_PREFIX) {
        let default = default?;
        super::validate_official_model_selection(default, model).ok()?;
        return Some((&default.id, model));
    }
    providers
        .resolve(reference)
        .map(|resolved| (resolved.provider.id(), resolved.upstream_model_id))
}

fn validate_resolvable_targets(
    routes: &[FailoverRoute],
    providers: &ProviderRegistry,
    default: Option<&crate::provider::ProviderDefinition>,
    require_all: bool,
) -> anyhow::Result<()> {
    let mut anonymous_sources = HashSet::new();
    for route in routes {
        let mut targets = HashSet::new();
        for reference in route.models() {
            let target = resolve_failover_target(reference, providers, default);
            let Some(target) = target else {
                anyhow::ensure!(
                    !require_all,
                    "failover route {} references unavailable model {reference}",
                    route.entry_model()
                );
                continue;
            };
            anyhow::ensure!(
                targets.insert(target),
                "failover route {} repeats the same provider model via {reference}",
                route.source
            );
            if route.id.is_none() && reference == &route.source {
                anyhow::ensure!(
                    anonymous_sources.insert(target),
                    "duplicate anonymous failover source: {reference}"
                );
            }
        }
        anyhow::ensure!(
            !targets.is_empty(),
            "failover route {} has no available provider models",
            route.entry_model()
        );
    }
    Ok(())
}
