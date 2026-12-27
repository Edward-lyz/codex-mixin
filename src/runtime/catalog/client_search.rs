//! Client-side tool discovery is selected before a request is routed. Both the
//! live catalog and a managed catalog restored from disk need the same evidence.

use std::collections::HashSet;

use crate::config::{FusionMode, GatewayConfig, OFFICIAL_MODEL_PREFIX};
use crate::provider::{ProviderRegistry, catalog_model_slug, unflatten_model_id};

#[derive(Default)]
pub(super) struct ClientSearchMembers {
    slugs: HashSet<String>,
    official: HashSet<String>,
}

impl ClientSearchMembers {
    pub(super) fn insert(&mut self, config: &GatewayConfig, slug: &str, provider: &str) {
        if config
            .default_openai_provider()
            .is_some_and(|p| p.id == provider)
            && let Some(id) = slug
                .strip_suffix(provider)
                .and_then(|id| id.strip_suffix('-'))
        {
            self.official.insert(id.to_ascii_lowercase());
        }
        self.slugs.insert(slug.to_owned());
    }

    pub(super) fn from_config(config: &GatewayConfig) -> anyhow::Result<Self> {
        let mut members = Self::default();
        if config.fusion_profiles.is_empty()
            && config.failover_routes.iter().all(|r| r.id.is_none())
        {
            return Ok(members);
        }
        // The capability cache may contain a probe which was committed before
        // its provider config update. Mirror live catalog annotation on a
        // private snapshot, preserving configured values and cache identity.
        let mut annotated = config.clone();
        super::CatalogService::annotate_provider_capabilities(&mut annotated)?;
        let config = &annotated;
        // Use the same effective endpoint and bridge policy as the serving
        // registry. Constructing a registry does not start any gateway tasks.
        let official = super::official_models::selected_official_models(config)?;
        // The legacy binding only publishes the current account selection.
        // Keep cold-start route placeholders out of its advertised models.
        let legacy = config
            .default_openai_provider()
            .filter(|primary| primary.is_default_account_binding())
            .map(|primary| {
                let ids = official
                    .iter()
                    .map(|model| model.id.clone())
                    .collect::<HashSet<_>>();
                (primary.id.as_str(), ids)
            });
        let registry = ProviderRegistry::new(
            super::official_models::runtime_provider_definitions(config, official),
        )?;
        for provider in registry.providers() {
            for model in &provider.definition().cached_models {
                if let Some((id, selected)) = &legacy
                    && provider.id() == *id
                    && !selected.contains(&model.id)
                {
                    continue;
                }
                if model.supports_tool_search != Some(true)
                    && !provider.bridges_client_search(model)
                {
                    continue;
                }
                let slug = catalog_model_slug(&model.id, provider.id());
                if registry.resolve(&slug).is_some() {
                    members.insert(config, &slug, provider.id());
                }
            }
        }
        Ok(members)
    }

    pub(super) fn supports_route(&self, config: &GatewayConfig, slug: &str) -> bool {
        let Some(members) = config.route_primary_member_models(slug) else {
            return false;
        };
        self.supports_members(config.route_fusion_profile(slug).map(|p| p.mode), &members)
    }

    pub(super) fn supports_members(&self, mode: Option<FusionMode>, members: &[String]) -> bool {
        matches!(mode, None | Some(FusionMode::TimeRotation))
            && !members.is_empty()
            && members.iter().all(|member| {
                if let Some(id) = member.strip_prefix(OFFICIAL_MODEL_PREFIX) {
                    return self.official.contains(&id.to_ascii_lowercase());
                }
                let decoded = unflatten_model_id(member);
                self.slugs.contains(decoded.as_deref().unwrap_or(member))
            })
    }
}
